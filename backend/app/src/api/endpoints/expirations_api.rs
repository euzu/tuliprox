//! `GET /api/v1/expirations`: provider accounts and users expiring within
//! the configured `web_ui.expiry_days` window (plus recently expired ones).
//!
//! Provider entries take `source.read`, user entries take `user.read`;
//! with neither the answer is `403`. Without web auth every caller may
//! read both, like the neighbouring unprotected routes.

use crate::api::{
    auth_middleware::{effective_permissions, validator_authenticated, VerifiedClaims},
    model::AppState,
    tasks::build_expirations,
};
use axum::{
    extract::State,
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Extension, Json, Router,
};
use shared::model::{ExpirationKind, ExpirationsDto, Permission};
use std::sync::Arc;

const MAX_ENTRIES: usize = 100;

type Claims = Option<Extension<VerifiedClaims>>;

/// Whether the caller holds `permission`. Without web auth there are no
/// claims and every caller may.
fn allowed(app_state: &Arc<AppState>, claims: &Claims, permission: Permission) -> bool {
    match claims {
        Some(Extension(VerifiedClaims(claims))) => effective_permissions(app_state, claims).contains(permission),
        None => !web_auth_enabled(app_state),
    }
}

fn web_auth_enabled(app_state: &AppState) -> bool {
    let config = app_state.app_config.config.load();
    let web_ui_enabled = config.web_ui.as_ref().is_some_and(|web_ui| web_ui.enabled);
    crate::api::main_api::is_web_auth_enabled(&config, web_ui_enabled)
}

fn respond(status: StatusCode, dto: Option<ExpirationsDto>) -> Response {
    let mut response = match dto {
        Some(dto) => (status, Json(dto)).into_response(),
        None => status.into_response(),
    };
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    response
}

async fn get_expirations(State(app_state): State<Arc<AppState>>, claims: Claims) -> Response {
    let can_provider = allowed(&app_state, &claims, Permission::SourceRead);
    let can_user = allowed(&app_state, &claims, Permission::UserRead);
    if !can_provider && !can_user {
        return respond(StatusCode::FORBIDDEN, None);
    }

    let config = app_state.app_config.config.load();
    let days = config
        .web_ui
        .as_ref()
        .map_or(shared::defaults::default_expiry_days(), tuliprox_core::model::WebUiConfig::expiry_days);
    let sources = app_state.app_config.sources.load_full();
    let api_proxy = app_state.app_config.api_proxy.load_full();
    let users: &[tuliprox_core::model::TargetUser] = api_proxy.as_ref().map_or(&[], |proxy| &proxy.user);
    let mut entries: Vec<_> = build_expirations(&sources.inputs, users, chrono::Utc::now().timestamp(), days)
        .into_iter()
        .filter(|entry| match entry.kind {
            ExpirationKind::Provider => can_provider,
            ExpirationKind::User => can_user,
        })
        .collect();
    let total = entries.len();
    entries.truncate(MAX_ENTRIES);

    respond(StatusCode::OK, Some(ExpirationsDto { days, entries, total }))
}

fn expirations_routes() -> Router<Arc<AppState>> { Router::new().route("/expirations", get(get_expirations)) }

pub(in crate::api::endpoints) fn expirations_api_register_with_permissions(
    app_state: &Arc<AppState>,
) -> Router<Arc<AppState>> {
    // Only the login is checked here: which kind a caller may read depends
    // on the permission, so the handler checks both.
    expirations_routes().layer(axum::middleware::from_fn_with_state(Arc::clone(app_state), validator_authenticated))
}

pub(in crate::api::endpoints) fn expirations_api_register_unprotected() -> Router<Arc<AppState>> {
    expirations_routes()
}

#[cfg(test)]
mod tests {
    use super::{expirations_api_register_unprotected, expirations_api_register_with_permissions, MAX_ENTRIES};
    use crate::{
        api::model::{create_test_app_state, AppState},
        auth::create_jwt_web_user,
        model::{Config, RbacGroup, SourcesConfig, WebAuthConfig, WebUiUser},
    };
    use axum::{
        body::Body,
        http::{header, Request, StatusCode},
    };
    use http_body_util::BodyExt;
    use shared::model::{
        ConfigInputDto, ExpirationKind, ExpirationsDto, Permission, PermissionSet, ProxyUserCredentialsDto,
        ProxyUserStatus, SourcesConfigDto, TargetUserDto, UserId, WebAuthConfigDto, WebUiConfigDto,
    };
    use std::sync::Arc;
    use tempfile::TempDir;
    use tower::ServiceExt;

    fn app_state_with(config: Config, provider_count: usize) -> Arc<AppState> {
        let state = create_test_app_state(config);
        let now = chrono::Utc::now().timestamp();
        let inputs: Vec<ConfigInputDto> = (0..provider_count)
            .map(|index| ConfigInputDto {
                name: format!("provider-{index:03}").into(),
                url: "http://provider-secret-url".to_string(),
                username: Some("provider-secret-user".to_string()),
                password: Some("provider-secret-pass".to_string()),
                exp_date: Some(now + 3_600 + i64::try_from(index).unwrap_or(0)),
                ..ConfigInputDto::default()
            })
            .collect();
        state.app_config.sources.store(Arc::new(
            SourcesConfig::try_from(&SourcesConfigDto { inputs, ..SourcesConfigDto::default() }).unwrap(),
        ));
        let api_proxy = shared::model::ApiProxyConfigDto {
            user: vec![TargetUserDto {
                target: "tv".to_string(),
                credentials: vec![
                    ProxyUserCredentialsDto {
                        username: "alice".to_string(),
                        password: "user-secret-pass".to_string(),
                        exp_date: Some(now + 3_600),
                        status: Some(ProxyUserStatus::Active),
                        ..ProxyUserCredentialsDto::default()
                    },
                    ProxyUserCredentialsDto {
                        username: "banned".to_string(),
                        password: "user-secret-pass".to_string(),
                        exp_date: Some(now + 3_600),
                        status: Some(ProxyUserStatus::Banned),
                        ..ProxyUserCredentialsDto::default()
                    },
                ],
            }],
            ..shared::model::ApiProxyConfigDto::default()
        };
        state.app_config.set_api_proxy_at_startup(tuliprox_core::model::ApiProxyConfig::from(&api_proxy)).unwrap();
        state
    }

    async fn call(router: &axum::Router, token: Option<&str>) -> (StatusCode, Option<ExpirationsDto>, String) {
        let mut builder = Request::builder().method("GET").uri("/expirations");
        if let Some(token) = token {
            builder = builder.header("Authorization", format!("Bearer {token}"));
        }
        let mut request = builder.body(Body::empty()).unwrap();
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 12345))));
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let cache = response
            .headers()
            .get(header::CACHE_CONTROL)
            .map(|value| value.to_str().unwrap_or_default().to_string())
            .unwrap_or_default();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let dto = serde_json::from_slice(&bytes).ok();
        (status, dto, cache)
    }

    #[tokio::test]
    async fn unprotected_lists_both_kinds_without_credentials() {
        let dir = TempDir::new().unwrap();
        let state =
            app_state_with(Config { storage_dir: dir.path().to_string_lossy().to_string(), ..Config::default() }, 2);
        let router = expirations_api_register_unprotected().with_state(Arc::clone(&state));
        let (status, dto, cache) = call(&router, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cache, "private, no-store");
        let dto = dto.unwrap();
        assert_eq!(dto.days, 7);
        assert_eq!(dto.total, 3);
        assert_eq!(dto.entries.len(), 3);
        assert_eq!(dto.entries[0].kind, ExpirationKind::User);
        assert_eq!(dto.entries[0].name, "alice");
        assert_eq!(dto.entries[0].group, "tv");
        assert_eq!(dto.entries[1].kind, ExpirationKind::Provider);
        let json = serde_json::to_string(&dto).unwrap();
        for secret in ["provider-secret-user", "provider-secret-pass", "provider-secret-url", "user-secret-pass"] {
            assert!(!json.contains(secret), "leaked {secret}");
        }
    }

    #[tokio::test]
    async fn permissions_filter_each_kind_and_deny_without_either() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let web_ui = WebUiConfigDto {
            enabled: true,
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "expirations-test".to_string(),
                secret: "expirations-test-secret".to_string(),
                ..WebAuthConfigDto::default()
            }),
            expiry_days: 5,
            ..WebUiConfigDto::default()
        };
        let mut config = Config {
            web_ui: Some((&web_ui).into()),
            storage_dir: dir.path().to_string_lossy().to_string(),
            ..Config::default()
        };
        let rights: [(&str, PermissionSet); 4] = [
            ("sources", Permission::SourceRead.into()),
            ("users", Permission::UserRead.into()),
            ("both", Permission::SourceRead | Permission::UserRead),
            ("system", Permission::SystemRead.into()),
        ];
        let pwd_version = WebAuthConfig::pwd_version_from_hash("password-hash");
        let Some(web_auth) = config.web_ui.as_mut().and_then(|web_ui| web_ui.auth.as_mut()) else {
            return Err("missing web auth".into());
        };
        web_auth.t_users = Some(
            rights
                .iter()
                .map(|(name, _)| WebUiUser {
                    username: (*name).to_string(),
                    password_hash: "password-hash".to_string(),
                    groups: vec![(*name).to_string()],
                })
                .collect(),
        );
        web_auth.t_groups = Some(
            rights
                .iter()
                .map(|(name, permissions)| RbacGroup { name: (*name).to_string(), permissions: *permissions })
                .collect(),
        );
        let mut tokens = Vec::new();
        for (name, permissions) in rights {
            tokens.push(create_jwt_web_user(web_auth, name, permissions, pwd_version, UserId::web(name))?);
        }
        let state = app_state_with(config, 2);
        let router = expirations_api_register_with_permissions(&state).with_state(Arc::clone(&state));

        let (status, dto, _) = call(&router, Some(&tokens[0])).await;
        assert_eq!(status, StatusCode::OK);
        let dto = dto.unwrap();
        assert_eq!(dto.days, 5);
        assert_eq!(dto.total, 2);
        assert!(dto.entries.iter().all(|entry| entry.kind == ExpirationKind::Provider));

        let (status, dto, _) = call(&router, Some(&tokens[1])).await;
        assert_eq!(status, StatusCode::OK);
        let dto = dto.unwrap();
        assert_eq!(dto.total, 1);
        assert_eq!(dto.entries[0].name, "alice");

        let (status, dto, _) = call(&router, Some(&tokens[2])).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(dto.unwrap().total, 3);

        let (status, dto, cache) = call(&router, Some(&tokens[3])).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(dto.is_none());
        assert_eq!(cache, "private, no-store");

        let (status, _, _) = call(&router, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        Ok(())
    }

    #[tokio::test]
    async fn entries_are_capped_at_100_while_total_counts_all() {
        let dir = TempDir::new().unwrap();
        let state = app_state_with(
            Config { storage_dir: dir.path().to_string_lossy().to_string(), ..Config::default() },
            MAX_ENTRIES + 5,
        );
        let router = expirations_api_register_unprotected().with_state(Arc::clone(&state));
        let (status, dto, _) = call(&router, None).await;
        assert_eq!(status, StatusCode::OK);
        let dto = dto.unwrap();
        assert_eq!(dto.entries.len(), MAX_ENTRIES);
        assert_eq!(dto.total, MAX_ENTRIES + 5 + 1);
    }
}
