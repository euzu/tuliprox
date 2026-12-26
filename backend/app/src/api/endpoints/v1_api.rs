use crate::{
    api::{
        api_utils::{internal_server_error, json_or_bin_response, try_unwrap_body},
        auth_middleware::permission_layer,
        endpoints::{
            expirations_api::{expirations_api_register_unprotected, expirations_api_register_with_permissions},
            extract_accept_header::ExtractAcceptHeader,
            failover_api::{failover_api_register_unprotected, failover_api_register_with_permissions},
            library_api::library_api_register,
            me_player_api::me_player_api_register,
            media_server_api::{media_server_api_register_protected, media_server_api_register_with_permissions},
            music::scrobbling::{
                subsonic_lastfm_callback_register, subsonic_scrobbling_api_register,
                subsonic_scrobbling_api_register_with_permissions,
            },
            rbac_api::{rbac_api_register, rbac_api_register_unprotected},
            recording_api::{recording_api_register, recording_availability_register, recording_enabled_layer},
            recording_media_api::recording_media_api_register,
            target_bouquet_api::{
                target_bouquet_api_register_unprotected, target_bouquet_api_register_with_permissions,
            },
            user_api::user_api_register,
            v1_api_config::{v1_api_config_register, v1_api_config_register_with_permissions},
            v1_api_mapping_files::{v1_api_mapping_files_register, v1_api_mapping_files_register_with_permissions},
            v1_api_playlist::{
                v1_api_playlist_register_protected, v1_api_playlist_register_public,
                v1_api_playlist_register_with_permissions,
            },
            v1_api_template_files::{v1_api_template_files_register, v1_api_template_files_register_with_permissions},
            v1_api_user::{v1_api_user_register, v1_api_user_register_with_permissions},
        },
        model::AppState,
    },
    utils::ip_checker::get_ips,
    VERSION,
};
use axum::response::IntoResponse;
use shared::{
    model::{permission::Permission, IpCheckDto, StatusCheck},
    utils::concat_path_leading_slash,
};
use std::{collections::BTreeMap, sync::Arc};
use tuliprox_session::EmitOutcome;

pub const API_V1_PATH: &str = "api/v1";

async fn create_ipinfo_check(app_state: &Arc<AppState>) -> Option<(Option<String>, Option<String>)> {
    let config = app_state.app_config.config.load();
    if let Some(ipcheck) = config.ipcheck.as_ref() {
        if let Ok(check) = get_ips(&app_state.http_clients.default.load(), ipcheck).await {
            return Some(check);
        }
    }
    None
}

pub async fn create_status_check(app_state: &Arc<AppState>) -> StatusCheck {
    let cache = match app_state.cache.load().as_ref().as_ref() {
        None => None,
        Some(lock) => Some(lock.read().await.get_size_text()),
    };
    let (active_users, active_user_connections, active_user_streams) = {
        let active_user = &app_state.active_users;
        let (user_count, connection_count) = active_user.active_users_and_connections().await;
        (user_count, connection_count, active_user.panel_streams().await)
    };

    let active_provider_connections =
        app_state.active_provider.active_connections().map(|c| c.into_iter().collect::<BTreeMap<_, _>>());

    StatusCheck {
        status: "ok".to_string(),
        version: VERSION.to_string(),
        build_time: crate::api::api_utils::get_build_time(),
        server_time: crate::api::api_utils::get_server_time(),
        uptime_secs: crate::api::api_utils::get_uptime_secs(),
        active_users,
        active_user_connections,
        active_provider_connections,
        active_user_streams,
        cache,
        reentry_suppressed_total: app_state.active_users.reentry_suppressed_total(),
        plugin_metrics: super::plugins_metrics_api::plugin_metrics(app_state).await,
    }
}
async fn status(axum::extract::State(app_state): axum::extract::State<Arc<AppState>>) -> axum::response::Response {
    let status = create_status_check(&app_state).await;
    match serde_json::to_string_pretty(&status) {
        Ok(pretty_json) => try_unwrap_body!(axum::response::Response::builder()
            .status(axum::http::StatusCode::OK)
            .header(axum::http::header::CONTENT_TYPE, mime::APPLICATION_JSON.to_string())
            .body(pretty_json)),
        Err(_) => axum::Json(status).into_response(),
    }
}

/// Diagnostics for the in-process event bus.
///
/// Answers "did that event actually fire, and was anything listening?" -
/// otherwise unanswerable without a debug build, and the first question
/// asked whenever a notification does not arrive. Behind `system.read`,
/// like `/status`.
async fn event_bus(axum::extract::State(app_state): axum::extract::State<Arc<AppState>>) -> axum::response::Response {
    let manager = &app_state.event_manager;
    let stats = manager.stats();

    let emitted: Vec<_> = stats
        .emitted()
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .map(|(kind, count)| serde_json::json!({ "event": kind.as_wire_name(), "count": count }))
        .collect();

    let recent: Vec<_> = manager
        .recent_events()
        .into_iter()
        .map(|entry| {
            serde_json::json!({
                "event": entry.kind.as_wire_name(),
                "uptime_millis": entry.uptime_millis,
                "outcome": match entry.outcome {
                    EmitOutcome::Delivered { receivers } => serde_json::json!({ "delivered": receivers }),
                    EmitOutcome::NoSubscribers => serde_json::json!("no_subscribers"),
                    EmitOutcome::Coalesced => serde_json::json!("coalesced"),
                },
            })
        })
        .collect();

    let body = serde_json::json!({
        "total_emitted": stats.total_emitted(),
        "no_subscribers": stats.no_subscribers(),
        "coalesced": stats.coalesced(),
        "lagged": stats.lagged(),
        "emitted": emitted,
        "recent": recent,
    });

    axum::Json(body).into_response()
}

async fn streams(
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> axum::response::Response {
    let streams = app_state.active_users.panel_streams().await;
    json_or_bin_response(accept.as_deref(), &streams).into_response()
}

/// Queues a `GeoIp` database update and answers once it finished, as before the queue.
async fn geoip_update(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    claims: Option<axum::Extension<crate::api::auth_middleware::VerifiedClaims>>,
) -> axum::response::Response {
    use shared::model::{JobState, JOB_LANE_GEOIP_UPDATE};
    if !app_state.app_config.config.load().is_geoip_enabled() {
        return axum::http::StatusCode::BAD_REQUEST.into_response();
    }
    let source = super::jobs_api::api_job_source(claims.as_ref());
    let (_, completion) = match app_state.system_jobs.submit_geoip_update_and_wait(source) {
        Ok(submitted) => submitted,
        Err(rejection) => return super::jobs_api::job_rejection_response(JOB_LANE_GEOIP_UPDATE, &rejection),
    };
    let job = completion.await;
    match job {
        Some(job) if job.state == JobState::Succeeded => axum::http::StatusCode::OK.into_response(),
        // Cancelled while waiting, or waited too long: the download did not run.
        Some(job) if matches!(job.state, JobState::Cancelled | JobState::Expired) => {
            axum::http::StatusCode::CONFLICT.into_response()
        }
        Some(job) if matches!(crate::api::model::job_error_kind(&job), Some("disabled" | "download_failed")) => {
            axum::http::StatusCode::BAD_REQUEST.into_response()
        }
        job => {
            log::error!("GeoIp update failed: {}", job.and_then(|job| job.error).unwrap_or_default());
            internal_server_error!()
        }
    }
}

async fn ipinfo(axum::extract::State(app_state): axum::extract::State<Arc<AppState>>) -> axum::response::Response {
    if let Some((ipv4, ipv6)) = create_ipinfo_check(&app_state).await {
        let ipcheck = IpCheckDto { ipv4, ipv6 };
        return match serde_json::to_string(&ipcheck) {
            Ok(json) => try_unwrap_body!(axum::response::Response::builder()
                .status(axum::http::StatusCode::OK)
                .header(axum::http::header::CONTENT_TYPE, mime::APPLICATION_JSON.to_string())
                .body(json)),
            Err(_) => axum::Json(ipcheck).into_response(),
        };
    }
    axum::http::StatusCode::BAD_REQUEST.into_response()
}

#[allow(clippy::too_many_lines)]
pub fn v1_api_register(
    web_auth_enabled: bool,
    app_state: &Arc<AppState>,
    web_ui_path: &str,
) -> axum::Router<Arc<AppState>> {
    let public_router = v1_api_playlist_register_public(axum::Router::new());
    // The Last.fm callback answers a browser coming back from
    // last.fm, so it never sits behind the admin auth layers.
    let public_router = public_router.merge(subsonic_lastfm_callback_register(axum::Router::new()));
    // The Web UI music media routes carry their bound token in the
    // query and never sit behind the JWT layers.
    let public_router = public_router.merge(super::music::me::music_media_api_register(axum::Router::new()));
    let public_router = if tuliprox_core::model::TV_CHANNELS_ENABLED {
        public_router.merge(super::tv_channels_api::tv_channel_preview_media_register(axum::Router::new()))
    } else {
        public_router
    };

    let system_read = axum::routing::Router::new()
        .route("/status", axum::routing::get(status))
        .route("/streams", axum::routing::get(streams))
        .route(
            "/streams/{stream_id}/failover-members",
            axum::routing::get(super::stream_failover_api::get_stream_failover_members),
        )
        .route("/ipinfo", axum::routing::get(ipinfo))
        .route("/events/stats", axum::routing::get(event_bus))
        .route("/stream-history", axum::routing::get(super::stream_history_api::stream_history_page_query))
        .route("/stream-history/summary", axum::routing::get(super::stream_history_api::stream_history_summary_query))
        .route("/qos-snapshots", axum::routing::get(super::stream_history_api::qos_snapshot_query))
        .route("/hls/origin-telemetry", axum::routing::get(super::stream_history_api::hls_origin_telemetry_query))
        .route(
            "/qos-snapshots/{stream_identity_key}",
            axum::routing::get(super::stream_history_api::qos_snapshot_detail_query),
        );

    let system_write = axum::routing::Router::new().route("/geoip/update", axum::routing::get(geoip_update)).route(
        "/streams/{stream_id}/failover-switch",
        axum::routing::post(super::stream_failover_api::post_stream_failover_switch),
    );

    let mut router = super::user_settings_api::user_settings_api_register(app_state)
        .merge(super::plugins_http_api::plugins_http_api_register(web_auth_enabled));

    if web_auth_enabled {
        router = router
            .merge(system_read.layer(permission_layer!(app_state, Permission::SystemRead)))
            .merge(system_write.layer(permission_layer!(app_state, Permission::SystemWrite)))
            .merge(v1_api_config_register_with_permissions(app_state))
            .merge(v1_api_mapping_files_register_with_permissions(app_state))
            .merge(v1_api_template_files_register_with_permissions(app_state))
            .merge(v1_api_user_register_with_permissions(axum::routing::Router::new(), app_state))
            .merge(v1_api_playlist_register_with_permissions(axum::routing::Router::new(), app_state))
            .merge(media_server_api_register_with_permissions(axum::routing::Router::new(), app_state))
            .merge(library_api_register(axum::routing::Router::new(), Some(app_state)))
            .merge(super::music::me::admin_music_api_register_with_permissions(app_state))
            .merge(super::music::metadata::music_metadata_api_register_with_permissions(app_state))
            .merge(target_bouquet_api_register_with_permissions(app_state))
            .merge(failover_api_register_with_permissions(app_state))
            .merge(super::jobs_api::jobs_api_register_with_permissions(app_state))
            .merge(subsonic_scrobbling_api_register_with_permissions(axum::routing::Router::new(), app_state))
            .merge(super::maintenance_api::maintenance_api_register_with_permissions(app_state))
            .merge(expirations_api_register_with_permissions(app_state))
            .merge(super::metadata_queue_api::metadata_queue_api_register_with_permissions(app_state))
            .merge(super::plugins_api::plugins_api_register_with_permissions(app_state))
            .merge(super::plugins_rpc_api::plugins_rpc_api_register_with_permissions(app_state))
            .merge(super::plugins_ui_api::plugins_ui_api_register_with_permissions(app_state))
            .merge(rbac_api_register(Arc::clone(app_state)))
            .merge(super::web_player_access_api::web_player_access_api_register(app_state))
            .merge(recording_availability_register(axum::routing::Router::new()))
            // `recording.enabled: false` turns the DVR off end to end:
            // the supervisors idle and the routes answer
            // `501 recording_disabled` instead of queueing work nothing
            // will run.
            .merge(
                recording_api_register(axum::routing::Router::new())
                    .merge(recording_media_api_register(axum::routing::Router::new()))
                    .layer(recording_enabled_layer!(app_state)),
            );
    } else {
        router = router
            .merge(system_read)
            .merge(system_write)
            .merge(v1_api_config_register(axum::routing::Router::new()))
            .merge(v1_api_mapping_files_register(axum::routing::Router::new()))
            .merge(v1_api_template_files_register(axum::routing::Router::new()))
            .merge(v1_api_user_register(axum::routing::Router::new()))
            .merge(v1_api_playlist_register_protected(axum::routing::Router::new()))
            .merge(media_server_api_register_protected(axum::routing::Router::new()))
            .merge(library_api_register(axum::routing::Router::new(), None))
            .merge(super::music::me::admin_music_api_register(axum::routing::Router::new()))
            .merge(super::music::metadata::music_metadata_api_register(axum::routing::Router::new()))
            .merge(target_bouquet_api_register_unprotected())
            .merge(failover_api_register_unprotected())
            .merge(super::jobs_api::jobs_api_register_unprotected())
            .merge(subsonic_scrobbling_api_register(axum::routing::Router::new()))
            .merge(super::maintenance_api::maintenance_api_register_unprotected())
            .merge(expirations_api_register_unprotected())
            .merge(super::metadata_queue_api::metadata_queue_api_register_unprotected())
            .merge(super::plugins_api::plugins_api_register_unprotected())
            .merge(super::plugins_rpc_api::plugins_rpc_api_register_unprotected())
            .merge(super::plugins_ui_api::plugins_ui_api_register_unprotected())
            .merge(rbac_api_register_unprotected(Arc::clone(app_state)))
            .merge(recording_availability_register(axum::routing::Router::new()))
            .merge(
                recording_api_register(axum::routing::Router::new())
                    .merge(recording_media_api_register(axum::routing::Router::new()))
                    .layer(recording_enabled_layer!(app_state)),
            );
    }

    if tuliprox_core::model::TV_CHANNELS_ENABLED {
        router = if web_auth_enabled {
            router.merge(super::tv_channels_api::tv_channels_api_register_with_permissions(app_state))
        } else {
            router.merge(super::tv_channels_api::tv_channels_api_register_unprotected(axum::routing::Router::new()))
        };
    }

    let config = app_state.app_config.config.load();
    let mut base_router = axum::routing::Router::new()
        .merge(me_player_api_register(web_ui_path))
        .merge(super::me_playback_api::player_stream_api_register(web_ui_path));

    if config.web_ui.as_ref().is_none_or(|c| c.user_ui_enabled) {
        base_router = base_router.merge(user_api_register(app_state, web_ui_path));
    }

    let api_prefix = concat_path_leading_slash(web_ui_path, API_V1_PATH);
    base_router.nest(&api_prefix, public_router).nest(&api_prefix, router)
}

#[cfg(test)]
mod tests {
    use super::create_status_check;
    use crate::{
        api::model::{create_test_app_state, AppState, ConnectionKind, ConnectionParams},
        auth::{create_jwt_web_user, Fingerprint},
        model::{Config, RecordingConfig},
    };
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use shared::{
        model::{Permission, PlaylistItemType, StreamChannel, WebAuthConfigDto, WebUiConfigDto, XtreamCluster},
        utils::Internable,
    };
    use std::{borrow::Cow, net::SocketAddr};
    use tower::ServiceExt;

    /// Test routers get a loopback peer address, as a real serve loop would provide.
    fn v1_api_register(
        web_auth_enabled: bool,
        app_state: &std::sync::Arc<AppState>,
        web_ui_path: &str,
    ) -> axum::Router<std::sync::Arc<AppState>> {
        super::v1_api_register(web_auth_enabled, app_state, web_ui_path)
            .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
    }

    /// A config whose DVR block is present and explicitly on or off.
    /// Built through the DTO so the `enabled` flag travels the same
    /// deserialize → domain path it does in production.
    ///
    fn config_with_recording_enabled(enabled: bool) -> Config {
        let recording_dto = shared::model::RecordingConfigDto { enabled, ..Default::default() };
        let recording_runtime = RecordingConfig::from(&recording_dto);
        Config {
            video: Some(tuliprox_core::model::VideoConfig {
                extensions: Vec::new(),
                web_search: None,
                recording: Some(recording_runtime),
            }),
            ..Config::default()
        }
    }

    fn config_with_recording_and_web_auth(recording_enabled: bool) -> Config {
        let mut config = config_with_recording_enabled(recording_enabled);
        let web_ui = WebUiConfigDto {
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "test".to_string(),
                secret: "test-secret".to_string(),
                ..WebAuthConfigDto::default()
            }),
            ..WebUiConfigDto::default()
        };
        config.web_ui = Some((&web_ui).into());
        config
    }

    #[tokio::test]
    async fn recording_routes_answer_not_implemented_when_the_dvr_is_disabled() {
        // `recording.enabled: false` has to be visible at the API edge,
        // not just in the schedulers: a client that keeps calling would
        // otherwise queue recordings nothing will ever run. 501 also
        // distinguishes "switched off here" from 403 and 404.
        let app_state = create_test_app_state(config_with_recording_enabled(false));
        let router = v1_api_register(false, &app_state, "").with_state(app_state);

        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/recording/requests")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
    }

    #[tokio::test]
    async fn me_capabilities_is_reachable_with_user_ui_disabled_and_player_api_enabled() {
        let mut config = config_with_recording_and_web_auth(false);
        if let Some(ref mut web_ui) = config.web_ui {
            web_ui.user_ui_enabled = false;
            web_ui.player_api_enabled = Some(true);
        }
        let app_state = create_test_app_state(config);
        let router = v1_api_register(false, &app_state, "").with_state(app_state);

        let response = router
            .oneshot(
                Request::builder().method("GET").uri("/api/v1/me/capabilities").body(Body::empty()).expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn user_api_route_answers_403_when_user_ui_disabled_after_startup_or_for_player_only_user() {
        use crate::auth::create_jwt_api_user;
        use shared::model::{ApiProxyConfigDto, PlayerFeaturesDto, ProxyUserCredentialsDto, TargetUserDto, UserId};

        let mut config = config_with_recording_and_web_auth(false);
        if let Some(ref mut web_ui) = config.web_ui {
            web_ui.user_ui_enabled = true;
        }
        let app_state = create_test_app_state(config);

        let web_auth = app_state.app_config.config.load().web_ui.as_ref().unwrap().auth.as_ref().unwrap().clone();

        let api_proxy_dto = ApiProxyConfigDto {
            user: vec![TargetUserDto {
                target: "main".to_string(),
                credentials: vec![
                    ProxyUserCredentialsDto {
                        username: "alice".to_string(),
                        password: "pass".to_string(),
                        ui_enabled: true,
                        ..Default::default()
                    },
                    ProxyUserCredentialsDto {
                        username: "bob_player_only".to_string(),
                        password: "pass".to_string(),
                        ui_enabled: false,
                        player_features: Some(PlayerFeaturesDto { api_enabled: Some(true), ..Default::default() }),
                        ..Default::default()
                    },
                ],
            }],
            ..Default::default()
        };
        let mut api_proxy = crate::model::ApiProxyConfig::from(&api_proxy_dto);
        for tu in &mut api_proxy.user {
            for cred in &mut tu.credentials {
                std::sync::Arc::make_mut(cred).resolve_plan(&std::collections::HashMap::new());
            }
        }
        app_state.app_config.set_api_proxy(api_proxy).unwrap();

        // Router built with user_ui_enabled: true
        let router = v1_api_register(false, &app_state, "").with_state(std::sync::Arc::clone(&app_state));

        let alice_token = create_jwt_api_user(&web_auth, "alice", UserId::api("alice")).unwrap();
        let bob_token = create_jwt_api_user(&web_auth, "bob_player_only", UserId::api("bob_player_only")).unwrap();

        // 1. Player-only user gets 403 on /api/v1/user/*
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/user/playlist/categories")
                    .header("Authorization", format!("Bearer {bob_token}"))
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        // 2. Config reloaded with user_ui_enabled false -> Alice gets 403 on /api/v1/user/*
        let mut new_config = (**app_state.app_config.config.load()).clone();
        if let Some(ref mut web_ui) = new_config.web_ui {
            web_ui.user_ui_enabled = false;
        }
        app_state.app_config.set_config(new_config).unwrap();

        let response = router
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/user/playlist/categories")
                    .header("Authorization", format!("Bearer {alice_token}"))
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn recording_routes_are_reachable_when_the_dvr_is_enabled() {
        // The mirror of the test above: the gate must not be a blanket
        // block. An explicitly enabled DVR reaches the handler, which
        // then rejects the unauthenticated call on its own terms —
        // anything other than 501 proves the layer let the request past.
        let app_state = create_test_app_state(config_with_recording_enabled(true));
        let router = v1_api_register(false, &app_state, "").with_state(app_state);

        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/recording/requests")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_ne!(response.status(), StatusCode::NOT_IMPLEMENTED);
    }

    #[tokio::test]
    async fn no_auth_router_exposes_recording_routes() {
        let app_state = create_test_app_state(config_with_recording_enabled(true));
        let router = v1_api_register(false, &app_state, "").with_state(app_state);

        for path in ["/api/v1/recording/requests", "/api/v1/library/recording/playback/missing"] {
            let response = router
                .clone()
                .oneshot(Request::builder().method("OPTIONS").uri(path).body(Body::empty()).expect("request"))
                .await
                .expect("response");

            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED, "missing route: {path}");
        }
    }

    #[tokio::test]
    async fn recording_availability_authenticates_before_reporting_disabled() -> Result<(), Box<dyn std::error::Error>>
    {
        let app_state = create_test_app_state(Config::default());
        let router = v1_api_register(true, &app_state, "").with_state(app_state);

        let response = router
            .oneshot(Request::builder().method("GET").uri("/api/v1/recording/availability").body(Body::empty())?)
            .await?;

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        Ok(())
    }

    #[tokio::test]
    async fn recording_availability_reports_disabled_after_authenticated_recording_claim(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let config = config_with_recording_and_web_auth(false);
        let Some(web_auth) = config.web_ui.as_ref().and_then(|web_ui| web_ui.auth.as_ref()) else {
            return Err("missing test web auth".into());
        };
        let token = create_jwt_web_user(
            web_auth,
            "alice",
            Permission::RecordingRead.into(),
            0,
            shared::model::UserId::from("web:alice"),
        )?;
        let app_state = create_test_app_state(config);
        let router = v1_api_register(true, &app_state, "").with_state(app_state);

        let response = router
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/recording/availability")
                    .header("Authorization", format!("Bearer {token}"))
                    .body(Body::empty())?,
            )
            .await?;

        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        assert_eq!(body.as_ref(), br#"{"error":"recording_disabled"}"#);
        Ok(())
    }

    #[tokio::test]
    async fn recording_availability_reports_disabled_for_no_auth_token() -> Result<(), Box<dyn std::error::Error>> {
        let app_state = create_test_app_state(config_with_recording_enabled(false));
        let router = v1_api_register(false, &app_state, "").with_state(app_state);

        let response = router
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/v1/recording/availability")
                    .header("Authorization", format!("Bearer {}", shared::model::TOKEN_NO_AUTH))
                    .body(Body::empty())?,
            )
            .await?;

        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        assert_eq!(body.as_ref(), br#"{"error":"recording_disabled"}"#);
        Ok(())
    }

    #[tokio::test]
    async fn status_snapshot_removes_released_direct_series_stream() {
        let app_state = create_test_app_state(Config::default());
        let addr: SocketAddr = "127.0.0.1:55070".parse().expect("test address");
        let fingerprint = Fingerprint::new("status-series".to_string(), "127.0.0.1".to_string(), addr);
        let channel = StreamChannel {
            target_id: 1,
            virtual_id: 70,
            group_virtual_id: None,
            provider_id: 1,
            input_name: "input".intern(),
            item_type: PlaylistItemType::Series,
            cluster: XtreamCluster::Series,
            group: "Series".intern(),
            title: "Episode".intern(),
            url: "http://provider.example/series/70.mkv".intern(),
            shared: false,
            shared_joined_existing: None,
            shared_stream_id: None,
            technical: None,
            epg_channel_id: None,
            epg_reference_ts: None,
            upstream_user_agent: None,
        };
        app_state.connection_manager.add_connection(&addr).await;
        let registered = app_state
            .connection_manager
            .update_connection(ConnectionParams {
                meter_uid: 0,
                username: "status-user",
                max_connections: 1,
                soft_connections: 0,
                connection_kind: ConnectionKind::Normal,
                priority: 0,
                soft_priority: 0,
                fingerprint: &fingerprint,
                provider: "provider".intern(),
                stream_channel: &channel,
                user_agent: Cow::Borrowed("ua"),
                session_token: None,
            })
            .await
            .expect("direct Series stream should register");

        let active = create_status_check(&app_state).await;
        assert_eq!(active.active_users, 1);
        assert_eq!(active.active_user_connections, 1);
        assert_eq!(active.active_user_streams.len(), 1);
        assert_eq!(active.active_user_streams[0].uid, registered.uid);

        app_state
            .active_users
            .release_stream_by_uid(&addr, registered.uid)
            .await
            .expect("registered stream should release");
        let clean = create_status_check(&app_state).await;
        assert_eq!(clean.active_users, 0);
        assert_eq!(clean.active_user_connections, 0);
        assert_eq!(clean.active_user_streams, [] as [shared::model::StreamInfo; 0]);
        assert_eq!(clean.active_provider_connections.unwrap_or_default().values().sum::<usize>(), 0);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn lastfm_callback_and_scrobbling_permissions_through_v1_mount() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::TempDir::new()?;
        let mut config = config_with_recording_and_web_auth(true);
        config.storage_dir = dir.path().to_string_lossy().into_owned();
        let web_auth = config.web_ui.as_ref().and_then(|ui| ui.auth.as_ref()).cloned().ok_or("web auth present")?;
        let reader = create_jwt_web_user(
            &web_auth,
            "reader",
            Permission::UserRead.into(),
            0,
            shared::model::UserId::from("web:reader"),
        )?;
        let writer = create_jwt_web_user(
            &web_auth,
            "writer",
            Permission::UserWrite.into(),
            0,
            shared::model::UserId::from("web:writer"),
        )?;
        let app_state = create_test_app_state(config);
        let api_proxy_dto = shared::model::ApiProxyConfigDto {
            user: vec![shared::model::TargetUserDto {
                target: "main".to_string(),
                credentials: vec![shared::model::ProxyUserCredentialsDto {
                    username: "alice".to_string(),
                    password: "pass".to_string(),
                    music_id: Some("alice-id".to_string()),
                    ui_enabled: true,
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        app_state.app_config.set_api_proxy(crate::model::ApiProxyConfig::from(&api_proxy_dto))?;
        app_state.subsonic_users.seed_accounts_for_test(&[("alice", Some("alice-id"))]);
        app_state.subsonic_users.store_lastfm_pending(
            "tok-v1".to_string(),
            "music:alice-id".to_string(),
            "alice".to_string(),
            i64::MAX / 4,
            0,
            app_state.subsonic_users.epoch("music:alice-id"),
        );
        let router = v1_api_register(true, &app_state, "/admin").with_state(std::sync::Arc::clone(&app_state));

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("HEAD")
                    .uri("/admin/api/v1/subsonic/lastfm/callback?token=tok-v1")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED, "HEAD through the v1 mount");
        assert!(
            app_state.subsonic_users.take_lastfm_pending("tok-v1").is_some(),
            "HEAD through the v1 mount keeps the pending token"
        );

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/admin/api/v1/subsonic/users/alice/scrobbling")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/admin/api/v1/subsonic/users/alice/scrobbling")
                    .header("Authorization", format!("Bearer {reader}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/admin/api/v1/subsonic/users/alice/scrobbling")
                    .header("Authorization", format!("Bearer {writer}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let response = router
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/admin/api/v1/subsonic/users/alice/scrobbling/listenbrainz")
                    .header("Authorization", format!("Bearer {writer}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from("{\"token\":null}"))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        Ok(())
    }
}
