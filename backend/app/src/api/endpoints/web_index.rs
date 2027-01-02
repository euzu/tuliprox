use crate::{
    api::{
        api_utils::{serve_file, try_unwrap_body},
        auth_middleware::{opened_by_admin_without_web_player, AuthorizedClaims},
        model::AppState,
    },
    auth::{
        create_jwt_admin, create_jwt_api_user, create_jwt_opened_by, create_jwt_web_user, validate_opener,
        validate_password_version, verify_password, verify_token, AuthBearer,
    },
    model::{AppConfig, ProxyUserCredentials, WebAuthConfig},
};
use axum::{body::Body, http::Request, response::IntoResponse};
use base64::Engine;
use log::{debug, error, warn};
use lol_html::{element, RewriteStrSettings};
use rand::{rngs::SysRng, Rng, TryRng};
use serde_json::json;
use shared::{
    model::{
        AuthAuditEvent, EventMessage, EventSink, SignInDenyReason, TokenResponse, UserCredential, UserId, TOKEN_NO_AUTH,
    },
    utils::{concat_path_leading_slash, sanitize_sensitive_info, CONSTANTS},
};
use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use tower::{Service, ServiceExt};
use tower_http::services::ServeFile;

fn no_web_auth_token() -> impl axum::response::IntoResponse + Send {
    axum::Json(TokenResponse { token: TOKEN_NO_AUTH.to_string(), username: "admin".to_string() }).into_response()
}

fn api_user_can_authenticate(user: &ProxyUserCredentials) -> bool { user.ui_enabled || user.player_api_enabled() }

/// A 403 naming the account state, when the account itself (status, expiry,
/// broken plan or filter) forbids every access. Only reached after the
/// password matched, so the reason is not disclosed to a guesser.
fn account_state_refusal(app_config: &AppConfig, user: &ProxyUserCredentials) -> Option<axum::response::Response> {
    let reason = SignInDenyReason::from(&user.permission_denied_reason(app_config)?);
    Some((axum::http::StatusCode::FORBIDDEN, axum::Json(json!({"error": reason.as_ref()}))).into_response())
}

/// Publish one authentication decision.
///
/// Sign-ins and their failures went to `warn!` and nowhere else, so nothing
/// that subscribes to the bus - a notification channel, a plugin, an audit
/// sink - could see the events that matter most for spotting an intrusion.
fn emit_auth_audit(app_state: &Arc<AppState>, event: AuthAuditEvent) {
    app_state.event_manager.emit(EventMessage::AuthAudit(event));
}

/// A 429 carrying the wait, so a client backs off instead of hammering.
fn too_many_attempts(retry_after: std::time::Duration) -> axum::response::Response {
    let seconds = retry_after.as_secs().max(1);
    axum::http::Response::builder()
        .status(axum::http::StatusCode::TOO_MANY_REQUESTS)
        .header(axum::http::header::RETRY_AFTER, seconds.to_string())
        .body(axum::body::Body::empty())
        .unwrap_or_else(|_| axum::http::StatusCode::TOO_MANY_REQUESTS.into_response())
}

/// The outcome of one sign-in branch.
///
/// `Rejected` means "these are not valid credentials for this branch, try the
/// next one"; `Refused` is a decided answer the caller must return as-is,
/// which is what keeps an API user without Web UI or player API access from falling
/// through to the generic 401.
enum SignInAttempt {
    Issued(String),
    Refused(axum::response::Response),
    Rejected,
}

/// Sign in against `web_ui.auth`.
fn web_user_sign_in(web_auth: &WebAuthConfig, username: &str, password: &str) -> SignInAttempt {
    let Some(hash) = web_auth.get_user_password(username) else {
        return SignInAttempt::Rejected;
    };
    if !verify_password(hash, password.as_bytes()) {
        return SignInAttempt::Rejected;
    }

    let pwd_version = WebAuthConfig::pwd_version_from_hash(hash);
    let permissions = web_auth.resolve_permissions(username);
    let user_entry = web_auth
        .t_users
        .as_ref()
        .and_then(|users| users.iter().find(|user| user.username.eq_ignore_ascii_case(username)));
    let is_admin = user_entry.is_some_and(|user| user.groups.iter().any(|group| group.eq_ignore_ascii_case("admin")));
    let user_groups = user_entry.map(|user| user.groups.clone()).unwrap_or_default();
    debug!(
        "Web login success candidate: username='{username}', groups={user_groups:?}, is_admin={is_admin}, permissions={permissions}",
    );

    let token_result = if is_admin {
        create_jwt_admin(web_auth, username, pwd_version)
    } else {
        // From the configured name, not the typed one: sign-in matches web
        // users case-insensitively, and the subject must not depend on how
        // the user happened to type it.
        let subject_id = UserId::web(user_entry.map_or(username, |user| user.username.as_str()));
        create_jwt_web_user(web_auth, username, permissions, pwd_version, subject_id)
    };
    token_result.map_or(SignInAttempt::Rejected, SignInAttempt::Issued)
}

/// Sign in against the proxy API-user credentials. A token is issued when the
/// user may use the Web UI or the player API; each route checks its own class.
fn api_user_sign_in(
    app_state: &Arc<AppState>,
    web_auth: &WebAuthConfig,
    username: &str,
    password: &str,
    fingerprint: &crate::auth::Fingerprint,
) -> SignInAttempt {
    let Some(credentials) = app_state.app_config.get_user_credentials(username) else {
        return SignInAttempt::Rejected;
    };
    if !crate::auth::constant_time_eq(credentials.password.as_bytes(), password.as_bytes()) {
        return SignInAttempt::Rejected;
    }
    if let Some(response) = account_state_refusal(&app_state.app_config, &credentials) {
        return SignInAttempt::Refused(response);
    }
    if !api_user_can_authenticate(&credentials) {
        // A decided answer, not a rejection: the credentials were correct and
        // this principal is still allowed into neither Web UI nor Player API.
        return SignInAttempt::Refused(axum::http::StatusCode::FORBIDDEN.into_response());
    }
    if app_state.check_network_access(&credentials, fingerprint).is_err() {
        return SignInAttempt::Refused(axum::http::StatusCode::FORBIDDEN.into_response());
    }
    create_jwt_api_user(web_auth, username, UserId::api(&credentials.username))
        .map_or(SignInAttempt::Rejected, SignInAttempt::Issued)
}

async fn token(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    fingerprint: crate::auth::Fingerprint,
    axum::extract::Json(mut req): axum::extract::Json<UserCredential>,
) -> impl axum::response::IntoResponse + Send {
    let config = &app_state.app_config.config.load();
    let Some(web_auth) = config.web_ui.as_ref().and_then(|c| c.auth.as_ref()) else {
        return no_web_auth_token().into_response();
    };
    if !web_auth.enabled {
        return no_web_auth_token().into_response();
    }

    let throttle_ip = fingerprint.trusted_addr().to_string();
    let client_ip: Arc<str> = Arc::from(throttle_ip.as_str());
    let username = req.username.clone();

    // Before the argon2 verify, not after: the point is to stop a password
    // list, and an attacker who can still force the hash on every attempt has
    // not been slowed down.
    if let Some(retry_after) = app_state.auth.login_throttle.retry_after(&username, &throttle_ip) {
        warn!(
            "Sign-in throttled for '{}' from {}; {}s remaining",
            sanitize_sensitive_info(&username),
            throttle_ip,
            retry_after.as_secs()
        );
        emit_auth_audit(&app_state, AuthAuditEvent::sign_in_throttled(Arc::from(username.as_str()), client_ip));
        req.zeroize();
        return too_many_attempts(retry_after);
    }

    if !(username.is_empty() || req.password.is_empty()) {
        // Sequential and short-circuiting: the API branch must not run once
        // the web branch has answered. It compares credentials and can
        // allocate a persisted subject id, neither of which a successful web
        // sign-in should trigger.
        let mut attempt = web_user_sign_in(web_auth, &username, &req.password);
        if matches!(attempt, SignInAttempt::Rejected) {
            attempt = api_user_sign_in(&app_state, web_auth, &username, &req.password, &fingerprint);
        }
        match attempt {
            SignInAttempt::Issued(token) => {
                app_state.auth.login_throttle.record_success(&username, &throttle_ip);
                emit_auth_audit(&app_state, AuthAuditEvent::sign_in_succeeded(Arc::from(username.as_str()), client_ip));
                req.zeroize();
                return axum::Json(TokenResponse { token, username }).into_response();
            }
            SignInAttempt::Refused(response) => {
                req.zeroize();
                return response;
            }
            SignInAttempt::Rejected => {}
        }
    }

    app_state.auth.login_throttle.record_failure(&username, &throttle_ip);
    emit_auth_audit(&app_state, AuthAuditEvent::sign_in_failed(Arc::from(username.as_str()), client_ip));
    warn!("Sign-in rejected for '{}' from {}", sanitize_sensitive_info(&username), throttle_ip);
    req.zeroize();
    axum::http::StatusCode::UNAUTHORIZED.into_response()
}

/// The permission required to end somebody else's sessions.
const REVOKE_PERMISSION: u32 = shared::model::permission::Permission::UserWrite as u32;

/// Revoke every token already issued to one principal.
///
/// The requirement is in the signature rather than a router layer, because the
/// `/auth` routes are mounted before any state is available to build one.
async fn revoke_user_tokens(
    AuthorizedClaims(actor): AuthorizedClaims<REVOKE_PERMISSION>,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(username): axum::extract::Path<String>,
) -> impl axum::response::IntoResponse + Send {
    // Both namespaces: an operator names a principal, not a namespace, and a
    // username can exist in either.
    let web_user =
        app_state.app_config.config.load().web_ui.as_ref().and_then(|web_ui| web_ui.auth.as_ref()).and_then(|auth| {
            auth.t_users
                .as_ref()
                .and_then(|users| users.iter().find(|user| user.username.eq_ignore_ascii_case(&username)))
                .map(|user| (UserId::web(&user.username), auth.is_admin(&user.username)))
        });
    let is_admin = web_user.as_ref().is_some_and(|(_, is_admin)| *is_admin);
    let web_user = web_user.map(|(subject, _)| subject);
    let api_user = app_state.app_config.get_user_credentials(&username).map(|user| UserId::api(&user.username));
    let subjects: Vec<_> = [web_user, api_user].into_iter().flatten().collect();

    if subjects.is_empty() {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }

    let revocations = &app_state.auth.token_revocations;
    let revoked = if is_admin {
        revocations.revoke_administrator_now(&subjects).await
    } else {
        revocations.revoke_subjects_now(&subjects).await
    };
    if let Err(err) = revoked {
        error!("Cannot persist token revocation for '{username}': {err}");
        return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    warn!("'{}' revoked every token issued to '{username}'", actor.username);
    axum::http::StatusCode::NO_CONTENT.into_response()
}

/// Revoke every token issued to every principal.
///
/// The response to a compromise. Short of rotating the signing secret this was
/// not possible at all, and rotating the secret is not reversible or auditable.
async fn revoke_all_tokens(
    AuthorizedClaims(actor): AuthorizedClaims<REVOKE_PERMISSION>,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl axum::response::IntoResponse + Send {
    if let Err(err) = app_state.auth.token_revocations.revoke_all_now().await {
        error!("Cannot persist a global token revocation: {err}");
        return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    warn!("'{}' revoked every token issued to every principal", actor.username);
    axum::http::StatusCode::NO_CONTENT.into_response()
}

async fn token_refresh(
    AuthBearer(token): AuthBearer,
    fingerprint: crate::auth::Fingerprint,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl axum::response::IntoResponse + Send {
    let config = &app_state.app_config.config.load();
    match &config.web_ui.as_ref().and_then(|c| c.auth.as_ref()) {
        None => no_web_auth_token().into_response(),
        Some(web_auth) => {
            if !web_auth.enabled {
                return no_web_auth_token().into_response();
            }
            let secret_key = web_auth.secret.as_ref();
            let maybe_token_data = verify_token(&token, secret_key, &web_auth.issuer);
            if let Some(token_data) = maybe_token_data {
                let claims = token_data.claims;
                // A revoked token must not be exchangeable for a fresh one -
                // that would make revocation a formality.
                if app_state.auth.token_revocations.is_revoked(&claims).await {
                    return axum::http::StatusCode::UNAUTHORIZED.into_response();
                }
                let username = claims.username.as_str();

                if claims.is_api_user() {
                    let Some(user) = app_state.app_config.get_user_credentials(username) else {
                        return axum::http::StatusCode::UNAUTHORIZED.into_response();
                    };
                    if let Some(response) = account_state_refusal(&app_state.app_config, &user) {
                        return response;
                    }
                    if !api_user_can_authenticate(&user) {
                        return axum::http::StatusCode::FORBIDDEN.into_response();
                    }
                    if app_state.check_network_access(&user, &fingerprint).is_err() {
                        return axum::http::StatusCode::FORBIDDEN.into_response();
                    }
                    if validate_opener(web_auth, &claims).is_err() {
                        return axum::http::StatusCode::UNAUTHORIZED.into_response();
                    }
                    // The renewal does not go through validate_api_user_account, so the web player right is tested here too.
                    if opened_by_admin_without_web_player(&claims, &user) {
                        return axum::http::StatusCode::FORBIDDEN.into_response();
                    }
                    let issue = || match &claims.opened_by {
                        Some(opener) => {
                            create_jwt_opened_by(web_auth, &user.username, opener.clone(), claims.pwd_version)
                        }
                        None => create_jwt_api_user(web_auth, username, UserId::api(&user.username)),
                    };
                    if let Some(Ok(token)) = app_state.auth.token_revocations.renew(&claims, issue).await {
                        return axum::Json(TokenResponse { token, username: claims.username }).into_response();
                    }
                    return axum::http::StatusCode::UNAUTHORIZED.into_response();
                }

                let Some(users) = web_auth.t_users.as_ref() else {
                    return axum::http::StatusCode::UNAUTHORIZED.into_response();
                };
                let Some(user) = users.iter().find(|candidate| candidate.username.eq_ignore_ascii_case(username))
                else {
                    return axum::http::StatusCode::UNAUTHORIZED.into_response();
                };

                let current_pwd_version = WebAuthConfig::pwd_version_from_hash(&user.password_hash);
                // This used to read `pwd_version != 0 && pwd_version != current`,
                // so a token carrying `0` skipped the check entirely.
                if validate_password_version(&claims, current_pwd_version).is_err() {
                    return axum::http::StatusCode::UNAUTHORIZED.into_response();
                }

                let is_admin = user.groups.iter().any(|group| group.eq_ignore_ascii_case("admin"));
                let resolved_permissions = web_auth.resolve_permissions(username);
                debug!(
                    "Web token refresh: username='{}', groups={:?}, is_admin={}, permissions={}",
                    username, user.groups, is_admin, resolved_permissions
                );
                let issue = || {
                    if is_admin {
                        create_jwt_admin(web_auth, username, current_pwd_version)
                    } else {
                        create_jwt_web_user(
                            web_auth,
                            username,
                            resolved_permissions,
                            current_pwd_version,
                            UserId::web(&user.username),
                        )
                    }
                };
                if let Some(Ok(token)) = app_state.auth.token_revocations.renew(&claims, issue).await {
                    return axum::Json(TokenResponse { token, username: user.username.clone() }).into_response();
                }
            }
            axum::http::StatusCode::UNAUTHORIZED.into_response()
        }
    }
}

/// What the web player needs beyond `default-src 'self'`: segments reach the video element and the demuxer worker as
/// blobs. A browser honours only the first of two equal directives, so a configured one replaces ours.
fn player_policy(custom: &[String]) -> Vec<String> {
    ["media-src", "worker-src"]
        .into_iter()
        .filter(|name| {
            !custom.iter().flat_map(|attribute| attribute.split(';')).any(|directive| {
                directive.split_whitespace().next().is_some_and(|word| word.eq_ignore_ascii_case(name))
            })
        })
        .map(|name| format!("{name} 'self' blob:"))
        .collect()
}

/// Adds `nonce` to all <script> tags that do not yet have one.
/// Also removes any existing <meta http-equiv="Content-Security-Policy"> tags.
fn inject_nonce_with_parser(html: String, nonce_b64: &str) -> String {
    let settings = RewriteStrSettings::new()
        // 1) All <script> without nonce -> add nonce
        .append_element_content_handler(element!("script:not([nonce])", move |el| {
            el.set_attribute("nonce", nonce_b64)?;
            Ok(())
        }))
        // 2) All <style> without nonce -> add nonce
        .append_element_content_handler(element!("style:not([nonce])", move |el| {
            el.set_attribute("nonce", nonce_b64)?;
            Ok(())
        }))
        // 3) Remove meta CSP from HTML, if present
        .append_element_content_handler(element!("meta[http-equiv='Content-Security-Policy']", |el| {
            el.remove();
            Ok(())
        }));

    lol_html::rewrite_str(&html, settings).unwrap_or(html)
}

async fn index(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl axum::response::IntoResponse + Send {
    let config = &app_state.app_config.config.load();
    let path: PathBuf = [&config.api.web_root, "index.html"].iter().collect();
    match tokio::fs::read_to_string(&path).await {
        Ok(content) => {
            let mut new_content = {
                if let Some(web_ui_path) = &config.web_ui.as_ref().and_then(|c| c.path.as_ref()) {
                    // modify all url or src attributes in the html file
                    let mut the_content = CONSTANTS
                        .re_base_href
                        .replace_all(&content, |caps: &regex::Captures| {
                            format!(r#"{}="{}""#, &caps[1], concat_path_leading_slash(web_ui_path, &caps[2]))
                        })
                        .to_string();

                    // replace wasm paths
                    the_content = CONSTANTS
                        .re_base_href_wasm
                        .replace_all(&the_content, |caps: &regex::Captures| {
                            format!("'{}", concat_path_leading_slash(web_ui_path, &caps[1]))
                        })
                        .to_string();

                    let new_base = format!(r#"<base href="/{web_ui_path}/">"#);

                    if let Some(base_href_match) = CONSTANTS.re_base_href_tag.find(&the_content) {
                        let abs_start = base_href_match.start();
                        let abs_end = base_href_match.end();
                        the_content.replace_range(abs_start..abs_end, &new_base);
                    } else {
                        // replace base_href tag
                        let base_href = format!("<head>{new_base}");
                        if let Some(pos) = the_content.find("<head>") {
                            the_content.replace_range(pos..pos + 6, &base_href);
                        }
                    }
                    the_content
                } else {
                    content
                }
            };

            // ContentSecurityPolicy nonce
            let mut rnd = [0u8; 32];
            if SysRng.try_fill_bytes(&mut rnd).is_err() {
                rand::rng().fill_bytes(&mut rnd);
            }
            let nonce_b64 = base64::engine::general_purpose::STANDARD.encode(rnd);

            new_content = inject_nonce_with_parser(new_content, &nonce_b64);

            let mut builder = axum::response::Response::builder()
                .header(axum::http::header::CONTENT_TYPE, mime::TEXT_HTML_UTF_8.as_ref());
            if let Some(csp) =
                config.web_ui.as_ref().and_then(|w| w.content_security_policy.as_ref()).filter(|c| c.enabled)
            {
                let mut attrs = vec![
                    "default-src 'self'".to_string(),
                    format!("script-src 'self' 'wasm-unsafe-eval' 'nonce-{nonce_b64}'"),
                    "frame-ancestors 'none'".to_string(),
                ];

                attrs.extend(player_policy(csp.custom_attributes.as_deref().unwrap_or_default()));
                if let Some(custom) = &csp.custom_attributes {
                    attrs.extend(custom.clone());
                }

                for attr in &mut attrs {
                    *attr = attr.replace("{nonce_b64}", &nonce_b64);
                }
                builder = builder.header("Content-Security-Policy", attrs.join("; "));
            }
            return try_unwrap_body!(builder.body(new_content));
        }
        Err(err) => {
            error!("Failed to read web ui index.html: {err}");
        }
    }
    serve_file(&path, mime::TEXT_HTML_UTF_8.to_string(), None).await.into_response()
}

async fn index_config(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl axum::response::IntoResponse + Send {
    let config = &app_state.app_config.config.load();
    let path: PathBuf = [&config.api.web_root, "config.json"].iter().collect();
    if let Some(web_ui_path) = &config.web_ui.as_ref().and_then(|c| c.path.as_ref()) {
        match tokio::fs::read_to_string(&path).await {
            Ok(content) => {
                if let Ok(mut json_data) = serde_json::from_str::<serde_json::Value>(&content) {
                    if let Some(api) = json_data.get_mut("api") {
                        if let Some(api_url) = api.get_mut("apiUrl") {
                            if let Some(url) = api_url.as_str() {
                                let new_url = concat_path_leading_slash(web_ui_path, url);
                                *api_url = json!(new_url);
                            }
                        }
                        if let Some(auth_url) = api.get_mut("authUrl") {
                            if let Some(url) = auth_url.as_str() {
                                let new_url = concat_path_leading_slash(web_ui_path, url);
                                *auth_url = json!(new_url);
                            }
                        }
                    }
                    if let Some(app_logo) = json_data.get_mut("appLogo") {
                        if let Some(url) = app_logo.as_str() {
                            let new_url = concat_path_leading_slash(web_ui_path, url);
                            *app_logo = json!(new_url);
                        }
                    }
                    if let Some(ws_url) = json_data.get_mut("wsUrl") {
                        if let Some(url) = ws_url.as_str() {
                            let new_url = concat_path_leading_slash(web_ui_path, url);
                            *ws_url = json!(new_url);
                        }
                    }

                    if let Some(web_path) = json_data.get_mut("webPath") {
                        if let Some(_path) = web_path.as_str() {
                            let new_url = format!("/{web_ui_path}");
                            *web_path = json!(new_url);
                        }
                    } else {
                        json_data["webPath"] = json!(format!("/{web_ui_path}"));
                    }

                    if let Ok(json_content) = serde_json::to_string(&json_data) {
                        return try_unwrap_body!(axum::response::Response::builder()
                            .header(axum::http::header::CONTENT_TYPE, mime::APPLICATION_JSON.as_ref())
                            .body(axum::body::Body::from(json_content)));
                    }
                }
            }
            Err(err) => {
                error!("Failed to read web ui config.json: {err}");
            }
        }
    }
    serve_file(&path, mime::APPLICATION_JSON.to_string(), None).await.into_response()
}

pub fn index_register_without_path(web_dir_path: &Path) -> axum::Router<Arc<AppState>> {
    axum::Router::new()
        .nest(
            "/auth",
            axum::Router::new()
                .route("/token", axum::routing::post(token))
                .route("/refresh", axum::routing::post(token_refresh))
                .route("/revoke/{username}", axum::routing::post(revoke_user_tokens))
                .route("/revoke", axum::routing::post(revoke_all_tokens)),
        )
        .merge(
            axum::Router::new()
                .route("/", axum::routing::get(index))
                .fallback(axum::routing::get_service(tower_http::services::ServeDir::new(web_dir_path))),
        )
}

async fn serve_web_root_file(web_dir: &Path, filename: &str, req: Request<Body>) -> axum::response::Response {
    if filename.contains('/') || filename.contains('\\') || filename.contains('\0') {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }
    let mut components = Path::new(filename).components();
    if !matches!((components.next(), components.next()), (Some(Component::Normal(_)), None)) {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }
    let Ok(canonical_web_dir) = tokio::fs::canonicalize(web_dir).await else {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    };
    let full_path = web_dir.join(filename);
    let Ok(canonical_file_path) = tokio::fs::canonicalize(&full_path).await else {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    };
    if !canonical_file_path.starts_with(&canonical_web_dir) {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }
    if !tokio::fs::metadata(&canonical_file_path).await.is_ok_and(|meta| meta.is_file()) {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }
    let mime = mime_guess::from_path(&full_path).first_or_octet_stream();
    match ServeFile::new_with_mime(canonical_file_path, &mime).oneshot(req).await {
        Ok(response) => response.into_response(),
        Err(_) => axum::http::StatusCode::NOT_FOUND.into_response(),
    }
}

pub fn index_register_with_path(web_dir_path: &Path, web_ui_path: &str) -> axum::Router<Arc<AppState>> {
    let web_dir_path_clone = PathBuf::from(web_dir_path);
    let web_ui_router = axum::Router::new()
        .route("/", axum::routing::get(index))
        .route("/config.json", axum::routing::get(index_config))
        .route(
            "/{filename}",
            axum::routing::get(
                async move |axum::extract::Path(filename): axum::extract::Path<String>, req: Request<Body>| {
                    serve_web_root_file(&web_dir_path_clone, &filename, req).await
                },
            ),
        )
        .fallback({
            let mut serve_dir = tower_http::services::ServeDir::new(web_dir_path);
            let path_prefix = format!("/{web_ui_path}");
            move |req: axum::http::Request<_>| {
                let mut path = req.uri().path().to_string();

                if path.starts_with(&path_prefix) {
                    path = path[path_prefix.len()..].to_string();
                }
                if path.is_empty() {
                    path = "/".to_string();
                }

                let mut builder = axum::http::Uri::builder();
                if let Some(scheme) = req.uri().scheme() {
                    builder = builder.scheme(scheme.clone());
                }
                if let Some(authority) = req.uri().authority() {
                    builder = builder.authority(authority.clone());
                }
                // A malformed rewritten path must not panic the connection task; serve the original request instead
                let new_req = match builder.path_and_query(path).build() {
                    Ok(new_uri) => {
                        match axum::http::Request::builder().method(req.method()).uri(new_uri).body(req.into_body()) {
                            Ok(new_req) => new_req,
                            Err(err) => {
                                log::warn!("Failed to rebuild web ui fallback request: {err}");
                                return serve_dir.call(axum::http::Request::new(axum::body::Body::empty()));
                            }
                        }
                    }
                    Err(err) => {
                        log::warn!("Failed to rebuild web ui fallback uri: {err}");
                        return serve_dir.call(axum::http::Request::new(axum::body::Body::empty()));
                    }
                };

                serve_dir.call(new_req)
            }
        });

    let auth_router = axum::Router::new()
        .route("/token", axum::routing::post(token))
        .route("/refresh", axum::routing::post(token_refresh))
        .route("/revoke/{username}", axum::routing::post(revoke_user_tokens))
        .route("/revoke", axum::routing::post(revoke_all_tokens));

    let web_ui_path_clone = web_ui_path.to_string();
    axum::Router::new()
        .nest(&concat_path_leading_slash(web_ui_path, "auth"), auth_router)
        .route(
            &format!("/{web_ui_path}"),
            axum::routing::get(
                || async move { axum::response::Redirect::permanent(&format!("/{web_ui_path_clone}/")) },
            ),
        )
        .nest(&format!("/{web_ui_path}/"), web_ui_router)
}

#[cfg(test)]
mod tests {
    use super::{
        api_user_can_authenticate, api_user_sign_in, index_register_with_path, index_register_without_path,
        player_policy,
    };
    use crate::{
        api::model::create_test_app_state,
        auth::create_jwt_api_user,
        model::{ApiProxyConfig, Config, ProxyUserCredentials},
    };
    use axum::{
        body::{to_bytes, Body},
        http::{header, Method, Request, StatusCode},
        routing::{get, post},
        Router,
    };
    use shared::{
        model::{
            ApiProxyConfigDto, PlayerFeaturesDto, ProxyUserCredentialsDto, ProxyUserStatus, TargetUserDto,
            TokenResponse, UserId, WebAuthConfigDto, WebUiConfigDto,
        },
        utils::concat_path_leading_slash,
    };
    use std::{path::Path, sync::Arc};
    use tower::ServiceExt;

    #[test]
    fn configured_policies_replace_those_of_the_player() {
        assert_eq!(player_policy(&[]), ["media-src 'self' blob:", "worker-src 'self' blob:"]);
        let own = ["img-src *; Media-Src https://cdn.example".to_string()];
        assert_eq!(player_policy(&own), ["worker-src 'self' blob:"]);
    }

    /// Test routers get a loopback peer address, as a real serve loop would provide.
    fn mock_peer() -> axum::extract::connect_info::MockConnectInfo<std::net::SocketAddr> {
        axum::extract::connect_info::MockConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 12345)))
    }

    fn auth_with_user(username: &str, password: &str) -> crate::model::WebAuthConfig {
        crate::model::WebAuthConfig {
            enabled: true,
            issuer: "tuliprox".to_string(),
            secret: "0123456789abcdef0123456789abcdef".to_string(),
            token_ttl_mins: 60,
            userfile: None,
            groupfile: None,
            t_users: Some(vec![crate::model::WebUiUser {
                username: username.to_string(),
                password_hash: crate::auth::hash(password.as_bytes()).expect("hash"),
                groups: Vec::new(),
            }]),
            t_groups: Some(Vec::new()),
        }
    }

    #[test]
    fn a_web_subject_comes_from_the_configured_name_not_the_typed_one() {
        // Sign-in matches web users case-insensitively. Taking the typed name
        // would give one user a different id for every spelling.
        let auth = auth_with_user("Alice", "secret");
        for typed in ["Alice", "alice", "ALICE"] {
            let super::SignInAttempt::Issued(token) = super::web_user_sign_in(&auth, typed, "secret") else {
                panic!("{typed} should sign in");
            };
            let claims =
                crate::auth::verify_token(&token, auth.secret.as_bytes(), &auth.issuer).expect("valid token").claims;
            assert_eq!(claims.subject_id, Some(shared::model::UserId::web("Alice")), "typed as {typed}");
        }
    }

    #[tokio::test]
    async fn auth_route_remains_reachable_when_web_ui_uses_sub_path() {
        let web_ui_path = "tuli";
        let auth_router = Router::new().route("/token", post(|| async { StatusCode::OK }));
        let web_ui_router = Router::new().fallback(get(|| async { StatusCode::NOT_FOUND }));
        let router = Router::new()
            .nest(&concat_path_leading_slash(web_ui_path, "auth"), auth_router)
            .nest(&format!("/{web_ui_path}/"), web_ui_router);

        let response = router
            .oneshot(Request::builder().method(Method::POST).uri("/tuli/auth/token").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[test]
    fn test_api_user_can_authenticate_predicate() {
        let make_user = |ui_enabled: bool, api_enabled: Option<bool>| {
            let mut u = ProxyUserCredentials::default();
            u.ui_enabled = ui_enabled;
            u.player_features = tuliprox_core::model::PlayerFeatures { api_enabled, ..Default::default() };
            u
        };

        // Player-only user: ui_enabled: false, api_enabled: Some(true) -> true
        assert!(api_user_can_authenticate(&make_user(false, Some(true))));
        // Web-UI user: ui_enabled: true, api_enabled: Some(false) -> true
        assert!(api_user_can_authenticate(&make_user(true, Some(false))));
        // Both off: ui_enabled: false, api_enabled: Some(false) -> false
        assert!(!api_user_can_authenticate(&make_user(false, Some(false))));
        // Both off by default: ui_enabled: false, api_enabled: None -> false
        assert!(!api_user_can_authenticate(&make_user(false, None)));
        // Default on: ui_enabled: true, api_enabled: None -> true
        assert!(api_user_can_authenticate(&make_user(true, None)));
    }

    #[tokio::test]
    async fn token_login_and_refresh_player_only_and_both_off() {
        let web_ui_dto = WebUiConfigDto {
            enabled: true,
            user_ui_enabled: true,
            player_api_enabled: Some(true),
            auth: Some(WebAuthConfigDto {
                enabled: true,
                secret: "0123456789abcdef0123456789abcdef".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config { web_ui: Some((&web_ui_dto).into()), ..Default::default() };
        let app_state = create_test_app_state(config);

        let api_proxy_dto = ApiProxyConfigDto {
            user: vec![TargetUserDto {
                target: "main".to_string(),
                credentials: vec![
                    ProxyUserCredentialsDto {
                        username: "player_only".to_string(),
                        password: "pass".to_string(),
                        ui_enabled: false,
                        player_features: Some(PlayerFeaturesDto { api_enabled: Some(true), ..Default::default() }),
                        ..Default::default()
                    },
                    ProxyUserCredentialsDto {
                        username: "both_off".to_string(),
                        password: "pass".to_string(),
                        ui_enabled: false,
                        player_features: Some(PlayerFeaturesDto { api_enabled: Some(false), ..Default::default() }),
                        ..Default::default()
                    },
                ],
            }],
            ..Default::default()
        };
        let mut api_proxy = ApiProxyConfig::from(&api_proxy_dto);
        for tu in &mut api_proxy.user {
            for cred in &mut tu.credentials {
                Arc::make_mut(cred).resolve_plan(&std::collections::HashMap::new());
            }
        }
        app_state.app_config.set_api_proxy(api_proxy).unwrap();

        let web_auth = app_state.app_config.config.load().web_ui.as_ref().unwrap().auth.as_ref().unwrap().clone();

        let fp = crate::auth::Fingerprint::new(
            "fp".into(),
            "127.0.0.1".into(),
            std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        );

        // 1. Direct function test for api_user_sign_in
        let sign_in_player = api_user_sign_in(&app_state, &web_auth, "player_only", "pass", &fp);
        assert!(matches!(sign_in_player, super::SignInAttempt::Issued(_)));

        let sign_in_both_off = api_user_sign_in(&app_state, &web_auth, "both_off", "pass", &fp);
        assert!(matches!(sign_in_both_off, super::SignInAttempt::Refused(_)));

        // 2. HTTP POST /auth/token route test
        let router = index_register_without_path(Path::new("dummy")).with_state(app_state.clone()).layer(mock_peer());

        let mut req_player = Request::builder()
            .method(Method::POST)
            .uri("/auth/token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"username":"player_only","password":"pass"}"#))
            .unwrap();
        req_player
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 12345))));
        let resp_player = router.clone().oneshot(req_player).await.unwrap();
        assert_eq!(resp_player.status(), StatusCode::OK);
        let body_bytes = to_bytes(resp_player.into_body(), 65536).await.unwrap();
        let token_resp: TokenResponse = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(token_resp.username, "player_only");
        let player_token = token_resp.token;

        let mut req_both_off = Request::builder()
            .method(Method::POST)
            .uri("/auth/token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"username":"both_off","password":"pass"}"#))
            .unwrap();
        req_both_off
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 12345))));
        let resp_both_off = router.clone().oneshot(req_both_off).await.unwrap();
        assert_eq!(resp_both_off.status(), StatusCode::FORBIDDEN);

        // 3. HTTP POST /auth/refresh route test
        let req_refresh_player = Request::builder()
            .method(Method::POST)
            .uri("/auth/refresh")
            .header(header::AUTHORIZATION, format!("Bearer {player_token}"))
            .body(Body::empty())
            .unwrap();
        let resp_refresh = router.clone().oneshot(req_refresh_player).await.unwrap();
        assert_eq!(resp_refresh.status(), StatusCode::OK);

        let both_off_token = create_jwt_api_user(&web_auth, "both_off", UserId::api("both_off")).unwrap();
        let req_refresh_both_off = Request::builder()
            .method(Method::POST)
            .uri("/auth/refresh")
            .header(header::AUTHORIZATION, format!("Bearer {both_off_token}"))
            .body(Body::empty())
            .unwrap();
        let resp_refresh_both_off = router.oneshot(req_refresh_both_off).await.unwrap();
        assert_eq!(resp_refresh_both_off.status(), StatusCode::FORBIDDEN);
    }

    fn account_state_app_state(user_access_control: bool) -> Arc<crate::api::model::AppState> {
        let web_ui_dto = WebUiConfigDto {
            enabled: true,
            user_ui_enabled: true,
            player_api_enabled: Some(true),
            auth: Some(WebAuthConfigDto {
                enabled: true,
                secret: "0123456789abcdef0123456789abcdef".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config { web_ui: Some((&web_ui_dto).into()), user_access_control, ..Default::default() };
        let app_state = create_test_app_state(config);
        let user = |username: &str, status: Option<ProxyUserStatus>, exp_date: Option<i64>| ProxyUserCredentialsDto {
            username: username.to_string(),
            password: "pass".to_string(),
            ui_enabled: true,
            status,
            exp_date,
            ..Default::default()
        };
        let api_proxy_dto = ApiProxyConfigDto {
            user: vec![TargetUserDto {
                target: "main".to_string(),
                credentials: vec![
                    user("active", Some(ProxyUserStatus::Active), None),
                    user("disabled", Some(ProxyUserStatus::Disabled), None),
                    user("banned", Some(ProxyUserStatus::Banned), None),
                    user("pending", Some(ProxyUserStatus::Pending), None),
                    user("expired_status", Some(ProxyUserStatus::Expired), None),
                    user("expired_date", Some(ProxyUserStatus::Active), Some(chrono::Utc::now().timestamp() - 60)),
                    ProxyUserCredentialsDto { plan: Some("missing".to_string()), ..user("broken_plan", None, None) },
                ],
            }],
            ..Default::default()
        };
        let mut api_proxy = ApiProxyConfig::from(&api_proxy_dto);
        for tu in &mut api_proxy.user {
            for cred in &mut tu.credentials {
                Arc::make_mut(cred).resolve_plan(&std::collections::HashMap::new());
            }
        }
        app_state.app_config.set_api_proxy(api_proxy).unwrap();
        app_state
    }

    async fn post_token(router: &Router, username: &str, password: &str) -> (StatusCode, String) {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri("/auth/token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(format!(r#"{{"username":"{username}","password":"{password}"}}"#)))
            .unwrap();
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 12345))));
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), 65536).await.unwrap();
        (status, String::from_utf8_lossy(&body).to_string())
    }

    fn error_of(body: &str) -> String {
        serde_json::from_str::<serde_json::Value>(body).unwrap()["error"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn api_user_sign_in_is_refused_with_the_account_state() {
        let app_state = account_state_app_state(true);
        let router = index_register_without_path(Path::new("dummy")).with_state(app_state.clone()).layer(mock_peer());

        let (status, _) = post_token(&router, "active", "pass").await;
        assert_eq!(status, StatusCode::OK);

        for (username, reason) in [
            ("disabled", "account_disabled"),
            ("banned", "account_banned"),
            ("pending", "account_inactive"),
            ("expired_status", "account_expired"),
            ("expired_date", "account_expired"),
        ] {
            let (status, body) = post_token(&router, username, "pass").await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{username}");
            assert_eq!(error_of(&body), reason, "{username}");
        }

        // A wrong password never reveals the account state.
        let (status, body) = post_token(&router, "disabled", "wrong").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body, "");
    }

    #[tokio::test]
    async fn api_user_account_state_is_ignored_without_user_access_control() {
        let app_state = account_state_app_state(false);
        let router = index_register_without_path(Path::new("dummy")).with_state(app_state.clone()).layer(mock_peer());

        let (status, _) = post_token(&router, "disabled", "pass").await;
        assert_eq!(status, StatusCode::OK);

        // A broken plan denies every access regardless of the flag, so sign-in says so.
        let (status, body) = post_token(&router, "broken_plan", "pass").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(error_of(&body), "account_unavailable");
    }

    #[tokio::test]
    async fn api_user_token_of_a_disabled_account_is_neither_refreshed_nor_accepted() {
        let app_state = account_state_app_state(true);
        let router = index_register_without_path(Path::new("dummy")).with_state(app_state.clone()).layer(mock_peer());
        let web_auth = app_state.app_config.config.load().web_ui.as_ref().unwrap().auth.as_ref().unwrap().clone();
        // Issued before the account was disabled.
        let token = create_jwt_api_user(&web_auth, "disabled", UserId::api("disabled")).unwrap();

        let request = Request::builder()
            .method(Method::POST)
            .uri("/auth/refresh")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = to_bytes(response.into_body(), 65536).await.unwrap();
        assert_eq!(error_of(&String::from_utf8_lossy(&body)), "account_disabled");

        let claims = crate::api::auth_middleware::authenticate(&app_state, &token).await.unwrap();
        let result = crate::api::auth_middleware::validate_api_user_account(
            &app_state,
            &claims,
            crate::api::auth_middleware::ApiUserAccess::WebUi,
        );
        assert!(matches!(result, Err(crate::auth::AuthError::Forbidden)));
    }

    #[tokio::test]
    async fn test_api_user_token_and_refresh_enforces_network_access() {
        use shared::model::NetworkAccessDto;

        let web_ui_dto = WebUiConfigDto {
            enabled: true,
            user_ui_enabled: true,
            player_api_enabled: Some(true),
            auth: Some(WebAuthConfigDto {
                enabled: true,
                secret: "0123456789abcdef0123456789abcdef".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config { web_ui: Some((&web_ui_dto).into()), ..Default::default() };
        let app_state = create_test_app_state(config);

        let api_proxy_dto = ApiProxyConfigDto {
            user: vec![TargetUserDto {
                target: "main".to_string(),
                credentials: vec![ProxyUserCredentialsDto {
                    username: "net_user".to_string(),
                    password: "pass".to_string(),
                    ui_enabled: true,
                    player_features: Some(PlayerFeaturesDto { api_enabled: Some(true), ..Default::default() }),
                    network_access: Some(NetworkAccessDto {
                        allowed_countries: None,
                        allowed_networks: Some(vec!["10.0.0.0/8".to_string()]),
                    }),
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        let mut api_proxy = ApiProxyConfig::from(&api_proxy_dto);
        for tu in &mut api_proxy.user {
            for cred in &mut tu.credentials {
                Arc::make_mut(cred).resolve_plan(&std::collections::HashMap::new());
            }
        }
        app_state.app_config.set_api_proxy(api_proxy).unwrap();

        let router = index_register_without_path(Path::new("dummy")).with_state(app_state.clone());

        // 1. /auth/token from denied IP: 403
        let mut req_denied = Request::builder()
            .method(Method::POST)
            .uri("/auth/token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"username":"net_user","password":"pass"}"#))
            .unwrap();
        req_denied
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from(([192, 168, 1, 1], 12345))));
        let resp_denied = router.clone().oneshot(req_denied).await.unwrap();
        assert_eq!(resp_denied.status(), StatusCode::FORBIDDEN);

        // 2. /auth/token from allowed IP: 200
        let mut req_allowed = Request::builder()
            .method(Method::POST)
            .uri("/auth/token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"username":"net_user","password":"pass"}"#))
            .unwrap();
        req_allowed
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from(([10, 0, 0, 1], 12345))));
        let resp_allowed = router.clone().oneshot(req_allowed).await.unwrap();
        assert_eq!(resp_allowed.status(), StatusCode::OK);
        let body_bytes = to_bytes(resp_allowed.into_body(), 65536).await.unwrap();
        let token_resp: TokenResponse = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(token_resp.username, "net_user");
        let token = token_resp.token;

        // 3. /auth/refresh from denied IP: 403
        let mut req_refresh_denied = Request::builder()
            .method(Method::POST)
            .uri("/auth/refresh")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        req_refresh_denied
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from(([192, 168, 1, 1], 12345))));
        let resp_refresh_denied = router.oneshot(req_refresh_denied).await.unwrap();
        assert_eq!(resp_refresh_denied.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn opened_token_refresh_needs_the_web_player_the_users_own_token_does_not() {
        let web_ui_dto = WebUiConfigDto {
            enabled: true,
            user_ui_enabled: true,
            player_api_enabled: Some(true),
            auth: Some(WebAuthConfigDto {
                enabled: true,
                secret: "0123456789abcdef0123456789abcdef".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config { web_ui: Some((&web_ui_dto).into()), ..Default::default() };
        let app_state = create_test_app_state(config);
        let mut stored = (*app_state.app_config.config.load_full()).clone();
        if let Some(auth) = stored.web_ui.as_mut().and_then(|web_ui| web_ui.auth.as_mut()) {
            auth.t_users = Some(vec![crate::model::WebUiUser {
                username: "Admin".to_string(),
                password_hash: "admin-secret".to_string(),
                groups: vec!["admin".to_string()],
            }]);
        }
        app_state.app_config.config.store(Arc::new(stored));

        let set_web_player = |app_state: &Arc<crate::api::model::AppState>, web_player: bool| {
            let api_proxy_dto = ApiProxyConfigDto {
                user: vec![TargetUserDto {
                    target: "main".to_string(),
                    credentials: vec![ProxyUserCredentialsDto {
                        username: "alice".to_string(),
                        password: "pass".to_string(),
                        ui_enabled: true,
                        player_features: Some(PlayerFeaturesDto { web_player: Some(web_player), ..Default::default() }),
                        ..Default::default()
                    }],
                }],
                ..Default::default()
            };
            let mut api_proxy = ApiProxyConfig::from(&api_proxy_dto);
            for tu in &mut api_proxy.user {
                for cred in &mut tu.credentials {
                    Arc::make_mut(cred).resolve_plan(&std::collections::HashMap::new());
                }
            }
            app_state.app_config.set_api_proxy(api_proxy).unwrap();
        };
        set_web_player(&app_state, false);

        let web_auth = app_state.app_config.config.load().web_ui.as_ref().unwrap().auth.as_ref().unwrap().clone();
        let opened_token = crate::auth::create_jwt_opened_by(
            &web_auth,
            "alice",
            shared::model::Opener { username: "Admin".to_string(), iat: chrono::Utc::now().timestamp() },
            crate::model::WebAuthConfig::pwd_version_from_hash("admin-secret"),
        )
        .unwrap();
        let own_token = create_jwt_api_user(&web_auth, "alice", UserId::api("alice")).unwrap();

        let router = index_register_without_path(Path::new("dummy")).with_state(app_state.clone()).layer(mock_peer());
        let refresh = |token: &str| {
            Request::builder()
                .method(Method::POST)
                .uri("/auth/refresh")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap()
        };

        let refused = router.clone().oneshot(refresh(&opened_token)).await.unwrap();
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);

        let own = router.clone().oneshot(refresh(&own_token)).await.unwrap();
        assert_eq!(own.status(), StatusCode::OK);

        set_web_player(&app_state, true);
        let accepted = router.oneshot(refresh(&opened_token)).await.unwrap();
        assert_eq!(accepted.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn web_root_file_route_rejects_traversal_and_absolute_paths() {
        let dir = tempfile::tempdir().unwrap();
        let web_dir = dir.path().join("web");
        std::fs::create_dir_all(web_dir.join("subdir")).unwrap();
        std::fs::write(web_dir.join("ok.txt"), "hello").unwrap();
        let secret_path = dir.path().join("secret.txt");
        std::fs::write(&secret_path, "secret-value").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&secret_path, web_dir.join("link.txt")).unwrap();
        #[cfg(unix)]
        {
            let payload_path = web_dir.join("payload");
            std::fs::write(&payload_path, "console.log(1);").unwrap();
            std::os::unix::fs::symlink(&payload_path, web_dir.join("app.js")).unwrap();
        }

        let app_state = create_test_app_state(Config::default());
        let router = index_register_with_path(&web_dir, "admin").with_state(app_state);

        let ok =
            router.clone().oneshot(Request::builder().uri("/admin/ok.txt").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let ok_body = to_bytes(ok.into_body(), 1024).await.unwrap();
        assert_eq!(ok_body.as_ref(), b"hello");

        let head = router
            .clone()
            .oneshot(Request::builder().method(Method::HEAD).uri("/admin/ok.txt").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(head.status(), StatusCode::OK);
        let head_body = to_bytes(head.into_body(), 1024).await.unwrap();
        assert!(head_body.is_empty());

        #[cfg(unix)]
        {
            let js = router
                .clone()
                .oneshot(Request::builder().uri("/admin/app.js").body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(js.status(), StatusCode::OK);
            let content_type = js
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();
            assert!(content_type.contains("javascript"), "unexpected content-type: {content_type}");
            let js_body = to_bytes(js.into_body(), 1024).await.unwrap();
            assert_eq!(js_body.as_ref(), b"console.log(1);");
        }

        let encoded_abs = secret_path.to_string_lossy().replace('/', "%2f");
        let mut blocked = vec![
            "/admin/..%2fsecret.txt".to_string(),
            "/admin/..%2Fsecret.txt".to_string(),
            format!("/admin/{encoded_abs}"),
            "/admin/..%5csecret.txt".to_string(),
            "/admin/ok.txt%00".to_string(),
            "/admin/subdir".to_string(),
            "/admin/sub/..%2f..%2fsecret.txt".to_string(),
        ];
        #[cfg(unix)]
        blocked.push("/admin/link.txt".to_string());

        for uri in blocked {
            let response =
                router.clone().oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap()).await.unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), 4096).await.unwrap();
            assert!(!body.windows(b"secret-value".len()).any(|w| w == b"secret-value"), "secret leaked for {uri}");
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        }
    }

    #[tokio::test]
    async fn revoke_endpoints_require_auth_and_user_write_permission_and_index_config_serves_json() {
        use crate::auth::create_jwt_web_user;
        use shared::model::{PermissionSet, UserId, WebAuthConfigDto, WebUiConfigDto};

        let dir = tempfile::tempdir().unwrap();
        let web_dir = dir.path().join("web");
        std::fs::create_dir_all(&web_dir).unwrap();
        std::fs::write(web_dir.join("index.html"), "<html></html>").unwrap();
        std::fs::write(
            web_dir.join("config.json"),
            r#"{"api":{"apiUrl":"/api/v1","authUrl":"/auth"},"appLogo":"/logo.png","wsUrl":"/ws"}"#,
        )
        .unwrap();
        let userfile = dir.path().join("user.txt");
        let groupfile = dir.path().join("groups.txt");
        std::fs::write(&userfile, "Admin:hash:admin\nViewer:hash:viewer\n").unwrap();
        std::fs::write(&groupfile, "viewer:config.read\n").unwrap();

        let web_ui = WebUiConfigDto {
            path: Some("admin".to_string()),
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "web-index-test".into(),
                secret: "0123456789abcdef0123456789abcdef".into(),
                userfile: Some(userfile.to_string_lossy().into_owned()),
                groupfile: Some(groupfile.to_string_lossy().into_owned()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut config = Config { web_ui: Some((&web_ui).into()), ..Default::default() };
        config.api.web_root = web_dir.to_string_lossy().into_owned();
        let auth = config.web_ui.as_mut().and_then(|ui| ui.auth.as_mut()).unwrap();
        auth.prepare(dir.path().to_str().unwrap()).unwrap();
        let viewer_token = create_jwt_web_user(
            auth,
            "Viewer",
            PermissionSet::new(),
            crate::model::WebAuthConfig::pwd_version_from_hash("hash"),
            UserId::web("Viewer"),
        )
        .unwrap();

        let app_state = create_test_app_state(config);
        let router = super::index_register_with_path(&web_dir, "admin").with_state(app_state);

        for uri in ["/admin/auth/revoke", "/admin/auth/revoke/Viewer"] {
            let unauth = router
                .clone()
                .oneshot(Request::builder().method("POST").uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED, "{uri} unauthenticated");

            let wrong_perm = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header(header::AUTHORIZATION, format!("Bearer {viewer_token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(wrong_perm.status(), StatusCode::FORBIDDEN, "{uri} wrong permission");
        }

        let cfg_resp =
            router.oneshot(Request::builder().uri("/admin/config.json").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(cfg_resp.status(), StatusCode::OK);
        let cfg_bytes = to_bytes(cfg_resp.into_body(), 4096).await.unwrap();
        let cfg_json: serde_json::Value = serde_json::from_slice(&cfg_bytes).unwrap();
        assert_eq!(cfg_json["webPath"], "/admin");
        assert_eq!(cfg_json["api"]["apiUrl"], "/admin/api/v1");
    }
}
