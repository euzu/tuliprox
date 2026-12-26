//! Lets an administrator open the web player as one of the proxy users.
//!
//! What the player shows, how many streams it may open and where favourites and positions are stored all hang on a proxy
//! user. The administrator gets a token of the chosen user that hangs on their own sign-in and only reaches the player.

use crate::{
    api::{
        auth_middleware::{can_api_user_access, permission_layer, validator_admin, ApiUserAccess, VerifiedClaims},
        model::AppState,
    },
    auth::{create_jwt_opened_by, Fingerprint},
    model::ProxyUserCredentials,
};
use axum::{
    extract::{Extension, Json, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use log::{error, info};
use shared::model::{Opener, Permission, TokenResponse, WebPlayerOpenDto, WebPlayerUserDto};
use std::sync::Arc;

fn may_play(app_state: &AppState, user: &ProxyUserCredentials) -> bool {
    let config = app_state.app_config.config.load();
    user.player_features.web_player
        && can_api_user_access(config.web_ui.as_ref(), user, ApiUserAccess::PlayerApi)
        && !user.permission_denied(&app_state.app_config)
        && app_state.app_config.get_target_for_user(&user.username, &user.password).is_some()
}

/// The users the player can be opened as, by name.
async fn list_web_player_users(State(app_state): State<Arc<AppState>>) -> Json<Vec<WebPlayerUserDto>> {
    let api_proxy = app_state.app_config.api_proxy.load();
    let mut users: Vec<_> = api_proxy
        .iter()
        .flat_map(|proxy| &proxy.user)
        .flat_map(|target| target.credentials.iter().map(move |user| (target, user)))
        .filter(|(_, user)| may_play(&app_state, user))
        .map(|(target, user)| WebPlayerUserDto { username: user.username.clone(), target: target.target.clone() })
        .collect();
    users.sort_by_cached_key(|user| user.username.to_lowercase());
    Json(users)
}

async fn open_web_player(
    Extension(VerifiedClaims(admin)): Extension<VerifiedClaims>,
    fingerprint: Fingerprint,
    State(app_state): State<Arc<AppState>>,
    Json(request): Json<WebPlayerOpenDto>,
) -> Response {
    let Some(user) = app_state.app_config.get_user_credentials(&request.username) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // The networks of the user apply to the administrator too, every call of the player would be refused otherwise.
    if !may_play(&app_state, &user) || app_state.check_network_access(&user, &fingerprint).is_err() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let config = app_state.app_config.config.load();
    let Some(web_auth) = config.web_ui.as_ref().and_then(|web_ui| web_ui.auth.as_ref()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // The sign-in accepts any case, but the tokens of the administrator are revoked under the configured name.
    let Some(admin_name) = web_auth.configured_name(&admin.username) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    // The time of the token that allowed this request, so a revocation that happens meanwhile covers the player too.
    let opener = Opener { username: admin_name.to_string(), iat: admin.iat };
    match create_jwt_opened_by(web_auth, &user.username, opener, admin.pwd_version) {
        Ok(token) => {
            info!("'{}' opened the web player as '{}'", admin.username, user.username);
            Json(TokenResponse { token, username: user.username.clone() }).into_response()
        }
        Err(err) => {
            error!("Cannot issue a web player token: {err}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Only with web authentication: without it there are no tokens a player call could carry.
///
/// Group and permission are read live: whoever lost the admin group is refused at once.
pub fn web_player_access_api_register(app_state: &Arc<AppState>) -> Router<Arc<AppState>> {
    Router::new()
        .route("/web-player/users", get(list_web_player_users).post(open_web_player))
        .layer(axum::middleware::from_fn_with_state(Arc::clone(app_state), validator_admin))
        .layer(permission_layer!(app_state, Permission::UserWrite))
}

#[cfg(test)]
mod tests {
    use super::web_player_access_api_register;
    use crate::{
        api::{
            endpoints::{me_playback_api::player_stream_api_register, me_player_api::me_player_api_register},
            model::{create_test_app_state, AppState, PlayerItem, PlayerSession, PlayerTitle},
        },
        auth::{create_jwt_admin, create_jwt_api_user, create_jwt_opened_by, create_jwt_web_user},
        model::{ApiProxyConfig, Config, ConfigSource, SourcesConfig},
    };
    use axum::{
        body::{to_bytes, Body},
        extract::connect_info::MockConnectInfo,
        http::{Request, StatusCode},
        Router,
    };
    use shared::model::{
        permission::{Permission, PermissionSet, PERM_ALL},
        ApiProxyConfigDto, Opener, PlayerFeaturesDto, PlayerRecordingLevel, PlaylistItemType, ProxyUserCredentialsDto,
        ProxyUserStatus, TargetUserDto, UserId, WebAuthConfigDto, WebUiConfigDto,
    };
    use std::{collections::HashMap, net::SocketAddr, sync::Arc};
    use tower::ServiceExt;
    use tuliprox_core::model::ConfigTarget;

    fn user(username: &str, web_player: bool) -> ProxyUserCredentialsDto {
        ProxyUserCredentialsDto {
            username: username.to_string(),
            password: "pass".to_string(),
            ui_enabled: true,
            player_features: Some(PlayerFeaturesDto {
                web_player: Some(web_player),
                source_switch: Some(true),
                recording: Some(PlayerRecordingLevel::Shared),
                music: Some(true),
                sync: Some(true),
                plugin_rpc: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn web_user(username: &str, groups: &[&str]) -> crate::model::WebUiUser {
        crate::model::WebUiUser {
            username: username.to_string(),
            password_hash: String::new(),
            groups: groups.iter().map(ToString::to_string).collect(),
        }
    }

    fn state(storage: &std::path::Path) -> Arc<AppState> {
        let web_ui = WebUiConfigDto {
            enabled: true,
            user_ui_enabled: true,
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "test".to_string(),
                secret: "test-secret".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut web_ui = crate::model::WebUiConfig::from(&web_ui);
        if let Some(auth) = &mut web_ui.auth {
            auth.t_users = Some(vec![web_user("admin", &["admin"]), web_user("bob", &[])]);
        }
        let app_state = create_test_app_state(Config {
            storage_dir: storage.to_string_lossy().to_string(),
            web_ui: Some(web_ui),
            user_access_control: true,
            ..Default::default()
        });
        let target = Arc::new(ConfigTarget {
            managed_channels: Vec::new(),
            curation: None,
            id: 1,
            enabled: true,
            name: "main".into(),
            options: None,
            sort: None,
            filter: tuliprox_core::model::StagedFilter::default(),
            output: Vec::new(),
            rename: None,
            mapping_ids: None,
            mapping: Arc::default(),
            favourites: None,
            processing_order: shared::model::ProcessingOrder::default(),
            execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
        });
        app_state.app_config.sources.store(Arc::new(SourcesConfig {
            sources: vec![ConfigSource { inputs: Vec::new(), targets: vec![target] }],
            ..Default::default()
        }));
        let api_proxy = ApiProxyConfigDto {
            user: vec![
                TargetUserDto {
                    target: "main".to_string(),
                    credentials: vec![
                        user("zoe", true),
                        user("Alice", true),
                        user("no_player", false),
                        ProxyUserCredentialsDto { ui_enabled: false, ..user("no_access", true) },
                        ProxyUserCredentialsDto { status: Some(ProxyUserStatus::Disabled), ..user("disabled", true) },
                        ProxyUserCredentialsDto {
                            network_access: Some(shared::model::NetworkAccessDto {
                                allowed_networks: Some(vec!["10.9.0.0/16".to_string()]),
                                ..Default::default()
                            }),
                            ..user("elsewhere", true)
                        },
                    ],
                },
                TargetUserDto { target: "gone".to_string(), credentials: vec![user("no_target", true)] },
            ],
            ..Default::default()
        };
        let mut api_proxy = ApiProxyConfig::from(&api_proxy);
        for credentials in api_proxy.user.iter_mut().flat_map(|target| &mut target.credentials) {
            Arc::make_mut(credentials).resolve_plan(&HashMap::new());
        }
        app_state.app_config.api_proxy.store(Some(Arc::new(api_proxy)));
        app_state
    }

    async fn call(app: Router, method: &str, uri: &str, token: &str, body: &str) -> (StatusCode, serde_json::Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("request");
        let response = app.oneshot(request).await.expect("response");
        let status = response.status();
        let body = to_bytes(response.into_body(), 64 * 1024).await.expect("body");
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    #[tokio::test]
    async fn an_admin_plays_as_a_user_who_may_use_the_player() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_state = state(dir.path());
        let config = app_state.app_config.config.load();
        let auth = config.web_ui.as_ref().and_then(|web_ui| web_ui.auth.as_ref()).expect("auth");
        let version = crate::model::WebAuthConfig::pwd_version_from_hash("");
        let admin = create_jwt_admin(auth, "admin", version).expect("token");
        let web_user = create_jwt_web_user(auth, "bob", PERM_ALL, version, UserId::web("bob")).expect("token");
        let api_user = create_jwt_api_user(auth, "zoe", UserId::api("zoe")).expect("token");
        let peer = MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345)));
        let app = || web_player_access_api_register(&app_state).layer(peer).with_state(Arc::clone(&app_state));

        for token in [&web_user, &api_user] {
            assert_eq!(call(app(), "GET", "/web-player/users", token, "").await.0, StatusCode::FORBIDDEN);
            let (status, _) = call(app(), "POST", "/web-player/users", token, r#"{"username":"Alice"}"#).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }

        let (status, users) = call(app(), "GET", "/web-player/users", &admin, "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            users,
            serde_json::json!([
                {"username": "Alice", "target": "main"},
                {"username": "elsewhere", "target": "main"},
                {"username": "zoe", "target": "main"},
            ])
        );

        for (username, expected) in [
            ("nobody", StatusCode::NOT_FOUND),
            ("no_player", StatusCode::FORBIDDEN),
            ("no_access", StatusCode::FORBIDDEN),
            ("disabled", StatusCode::FORBIDDEN),
            ("elsewhere", StatusCode::FORBIDDEN),
            ("no_target", StatusCode::FORBIDDEN),
        ] {
            let body = format!(r#"{{"username":"{username}"}}"#);
            assert_eq!(call(app(), "POST", "/web-player/users", &admin, &body).await.0, expected, "{username}");
        }

        let (status, opened) = call(app(), "POST", "/web-player/users", &admin, r#"{"username":"Alice"}"#).await;
        assert_eq!((status, &opened["username"]), (StatusCode::OK, &serde_json::json!("Alice")));
        let token = opened["token"].as_str().expect("token");
        let player = me_player_api_register("").layer(peer).with_state(Arc::clone(&app_state));
        let (status, capabilities) = call(player, "GET", "/api/v1/me/capabilities", token, "").await;
        assert_eq!((status, &capabilities["web_player"]), (StatusCode::OK, &serde_json::json!(true)));
        assert_eq!(call(app(), "GET", "/web-player/users", token, "").await.0, StatusCode::FORBIDDEN);

        // Splitting a stream answers with the password of the user, so only the user may do it.
        assert_eq!(capabilities["source_switch"], true);
        assert_eq!(capabilities["stream_split"], false);
        let own = create_jwt_api_user(auth, "Alice", UserId::api("Alice")).expect("token");
        for (token, expected) in [(token, StatusCode::FORBIDDEN), (own.as_str(), StatusCode::NOT_FOUND)] {
            let player = me_player_api_register("").layer(peer).with_state(Arc::clone(&app_state));
            assert_eq!(call(player, "POST", "/api/v1/me/streams/1/split", token, "").await.0, expected);
        }
    }

    #[tokio::test]
    async fn an_open_player_ends_when_the_tokens_of_the_admin_are_revoked() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_state = state(dir.path());
        let config = app_state.app_config.config.load();
        let auth = config.web_ui.as_ref().and_then(|web_ui| web_ui.auth.as_ref()).expect("auth");
        let admin = create_jwt_admin(auth, "ADMIN", crate::model::WebAuthConfig::pwd_version_from_hash(""));
        let admin = admin.expect("token");
        let peer = MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345)));
        let app = web_player_access_api_register(&app_state).layer(peer).with_state(Arc::clone(&app_state));
        let opened = call(app.clone(), "POST", "/web-player/users", &admin, r#"{"username":"Alice"}"#).await.1;
        let token = opened["token"].as_str().expect("token");
        let player = || me_player_api_register("").layer(peer).with_state(Arc::clone(&app_state));
        assert_eq!(call(player(), "GET", "/api/v1/me/capabilities", token, "").await.0, StatusCode::OK);

        let now = chrono::Utc::now().timestamp();
        app_state.auth.token_revocations.revoke_subject(&UserId::web("admin"), now).await.expect("revoke");
        assert_eq!(call(player(), "GET", "/api/v1/me/capabilities", token, "").await.0, StatusCode::UNAUTHORIZED);
        let again = call(app, "POST", "/web-player/users", &admin, r#"{"username":"Alice"}"#).await.0;
        assert_eq!(again, StatusCode::UNAUTHORIZED, "the old token of the administrator opens no new player");
    }

    #[tokio::test]
    async fn an_opened_player_only_watches() {
        use crate::api::auth_middleware::{
            api_user_context, authenticate, effective_permissions, validate_api_user_account, ApiUserAccess,
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let app_state = state(dir.path());
        let config = app_state.app_config.config.load();
        let auth = config.web_ui.as_ref().and_then(|web_ui| web_ui.auth.as_ref()).expect("auth");
        let version = crate::model::WebAuthConfig::pwd_version_from_hash("");
        let opener = Opener { username: "admin".to_string(), iat: chrono::Utc::now().timestamp() };
        let delegated = create_jwt_opened_by(auth, "Alice", opener, version).expect("token");
        let own = create_jwt_api_user(auth, "Alice", UserId::api("Alice")).expect("token");
        for (token, access, allowed) in [
            (&own, ApiUserAccess::WebUi, true),
            (&own, ApiUserAccess::PlayerApi, true),
            (&delegated, ApiUserAccess::WebUi, false),
            (&delegated, ApiUserAccess::PlayerApi, true),
        ] {
            let claims = authenticate(&app_state, token).await.expect("claims");
            let entry = validate_api_user_account(&app_state, &claims, access);
            assert_eq!(entry.is_ok(), allowed, "{access:?}, opened by {:?}", claims.opened_by);
        }
        let fingerprint = crate::auth::Fingerprint::new("key".into(), "127.0.0.1".into(), ([127, 0, 0, 1], 1).into());
        for (token, own) in [(&own, true), (&delegated, false)] {
            let claims = authenticate(&app_state, token).await.expect("claims");
            let permissions = effective_permissions(&app_state, &claims);
            assert!(permissions.contains(Permission::RecordingRead));
            assert_eq!(permissions.contains(Permission::RecordingCreate), own);
            assert_eq!(permissions.contains(Permission::RecordingDelete), own);
            let context = api_user_context(&app_state, claims, &fingerprint).expect("context");
            assert_eq!(context.claims.permissions, permissions);
            let features = &context.user.player_features;
            assert!(features.web_player && features.source_switch);
            assert_eq!([features.music, features.sync, features.plugin_rpc], [own; 3]);
        }
        let stored = app_state.app_config.get_user_credentials("Alice").expect("user");
        assert!(stored.player_features.music, "the user keeps the features");
    }

    #[tokio::test]
    async fn a_running_title_ends_with_the_sign_in_that_started_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_state = state(dir.path());
        let config = app_state.app_config.config.load().as_ref().clone();
        let auth = config.web_ui.as_ref().and_then(|web_ui| web_ui.auth.as_ref()).expect("auth");
        let version = crate::model::WebAuthConfig::pwd_version_from_hash("");
        let iat = chrono::Utc::now().timestamp();
        let opener = Opener { username: "admin".to_string(), iat };
        let delegated = create_jwt_opened_by(auth, "Alice", opener, version).expect("token");
        let own = create_jwt_api_user(auth, "Alice", UserId::api("Alice")).expect("token");
        let mut ids = Vec::new();
        for token in [&delegated, &own] {
            let claims = crate::api::auth_middleware::authenticate(&app_state, token).await.expect("claims");
            let session = PlayerSession {
                username: "Alice".to_string(),
                admin: None,
                claims: Some(Arc::new(claims)),
                target_id: 1,
                title: PlayerTitle::Playlist(PlayerItem {
                    virtual_id: 1,
                    item_type: PlaylistItemType::Video,
                    extension: "mp4".to_string(),
                    archive: None,
                }),
            };
            ids.push(app_state.player_sessions.start(session, None, 2).expect("a free place"));
        }
        let peer = MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345)));
        let ask = |id: &str| {
            let app = player_stream_api_register("").layer(peer).with_state(Arc::clone(&app_state));
            let uri = format!("/api/v1/player/stream/{id}/1.mp4");
            async move { call(app, "GET", &uri, "", "").await.0 }
        };
        assert_ne!(ask(&ids[0]).await, StatusCode::FORBIDDEN);

        let mut without_admin = config.clone();
        without_admin.web_ui.as_mut().and_then(|web_ui| web_ui.auth.as_mut()).expect("auth").t_users =
            Some(vec![web_user("admin", &[])]);
        app_state.app_config.config.store(Arc::new(without_admin));
        assert_eq!(ask(&ids[0]).await, StatusCode::FORBIDDEN, "no administrator any more");
        app_state.app_config.config.store(Arc::new(config));
        assert_ne!(ask(&ids[0]).await, StatusCode::FORBIDDEN);

        app_state.auth.token_revocations.revoke_subject(&UserId::web("admin"), iat).await.expect("revoke");
        assert_eq!(ask(&ids[0]).await, StatusCode::FORBIDDEN, "revoked administrator");
        assert_ne!(ask(&ids[1]).await, StatusCode::FORBIDDEN, "the user keeps the own sign-in");
        let later = chrono::Utc::now().timestamp() + 1;
        app_state.auth.token_revocations.revoke_subject(&UserId::api("Alice"), later).await.expect("revoke");
        assert_eq!(ask(&ids[1]).await, StatusCode::FORBIDDEN, "revoked user");
    }

    #[tokio::test]
    async fn an_open_player_ends_with_the_account_of_the_admin() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_state = state(dir.path());
        let config = app_state.app_config.config.load().as_ref().clone();
        let auth = config.web_ui.as_ref().and_then(|web_ui| web_ui.auth.as_ref()).expect("auth");
        let admin = create_jwt_admin(auth, "admin", crate::model::WebAuthConfig::pwd_version_from_hash(""));
        let admin = admin.expect("token");
        let peer = MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345)));
        let app = web_player_access_api_register(&app_state).layer(peer).with_state(Arc::clone(&app_state));
        let opened = call(app, "POST", "/web-player/users", &admin, r#"{"username":"Alice"}"#).await.1;
        let auth_routes = || {
            crate::api::endpoints::web_index::index_register_without_path(dir.path())
                .layer(peer)
                .with_state(Arc::clone(&app_state))
        };
        let (status, renewed) =
            call(auth_routes(), "POST", "/auth/refresh", opened["token"].as_str().expect("token"), "").await;
        assert_eq!(status, StatusCode::OK);
        let own = create_jwt_api_user(auth, "Alice", UserId::api("Alice")).expect("token");

        let new_password =
            crate::model::WebUiUser { password_hash: "new".to_string(), ..web_user("admin", &["admin"]) };
        for (users, expected) in [
            (vec![web_user("admin", &["admin"])], StatusCode::OK),
            (vec![web_user("admin", &[])], StatusCode::UNAUTHORIZED),
            (vec![new_password], StatusCode::UNAUTHORIZED),
            (Vec::new(), StatusCode::UNAUTHORIZED),
        ] {
            let mut config = config.clone();
            config.web_ui.as_mut().and_then(|web_ui| web_ui.auth.as_mut()).expect("auth").t_users = Some(users);
            app_state.app_config.config.store(Arc::new(config));
            for token in [&opened["token"], &renewed["token"]] {
                let token = token.as_str().expect("token");
                let player = me_player_api_register("").layer(peer).with_state(Arc::clone(&app_state));
                assert_eq!(call(player, "GET", "/api/v1/me/capabilities", token, "").await.0, expected);
                assert_eq!(call(auth_routes(), "POST", "/auth/refresh", token, "").await.0, expected);
            }
            let player = me_player_api_register("").layer(peer).with_state(Arc::clone(&app_state));
            let status = call(player, "GET", "/api/v1/me/capabilities", &own, "").await.0;
            assert_eq!(status, StatusCode::OK, "the user keeps the own sign-in");
        }
    }

    #[tokio::test]
    async fn a_former_admin_is_refused_with_the_old_token() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_state = state(dir.path());
        let mut config = app_state.app_config.config.load().as_ref().clone();
        let auth = config.web_ui.as_mut().and_then(|web_ui| web_ui.auth.as_mut()).expect("auth");
        let password_hash = "bob-hash".to_string();
        let version = crate::model::WebAuthConfig::pwd_version_from_hash(&password_hash);
        let token = create_jwt_admin(auth, "bob", version).expect("token");
        let peer = MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345)));
        for (groups, expected) in [
            (vec!["admin".to_string()], StatusCode::OK),
            (Vec::new(), StatusCode::FORBIDDEN),
            (vec!["user_editors".to_string()], StatusCode::FORBIDDEN),
        ] {
            let auth = config.web_ui.as_mut().and_then(|web_ui| web_ui.auth.as_mut()).expect("auth");
            let mut permissions = PermissionSet::new();
            permissions.set(Permission::UserWrite);
            auth.t_groups = Some(vec![crate::model::RbacGroup { name: "user_editors".to_string(), permissions }]);
            auth.t_users = Some(vec![crate::model::WebUiUser {
                username: "bob".to_string(),
                password_hash: password_hash.clone(),
                groups,
            }]);
            app_state.app_config.config.store(Arc::new(config.clone()));
            let app = web_player_access_api_register(&app_state).layer(peer).with_state(Arc::clone(&app_state));
            let body = r#"{"username":"Alice"}"#;
            assert_eq!(call(app.clone(), "GET", "/web-player/users", &token, "").await.0, expected);
            assert_eq!(call(app, "POST", "/web-player/users", &token, body).await.0, expected);
        }

        let auth = config.web_ui.as_mut().and_then(|web_ui| web_ui.auth.as_mut()).expect("auth");
        auth.t_users = Some(Vec::new());
        app_state.app_config.config.store(Arc::new(config));
        let app = web_player_access_api_register(&app_state).layer(peer).with_state(Arc::clone(&app_state));
        for (method, body) in [("GET", ""), ("POST", r#"{"username":"Alice"}"#)] {
            let status = call(app.clone(), method, "/web-player/users", &token, body).await.0;
            // A deleted administrator is refused by the authentication itself, before the admin check of the route.
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} of a deleted administrator");
        }
    }
}
