use super::{
    permissions::{decode_permissions, filter_api_proxy_by_permissions, has_any_permission},
    revision::{read_file_revision, require_matching_revision, response_with_revision_header},
};
use crate::{
    api::{api_utils::internal_server_error, model::AppState},
    auth::AuthBearer,
    config_loader::read_api_proxy_file_with_templates_allowing_duplicate_subsonic_passwords,
    model::ApiProxyConfig,
};
use axum::{
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use log::error;
use serde_json::json;
use shared::{
    error::TuliproxError,
    model::{
        permission::{Permission, PermissionSet},
        ApiProxyConfigDto,
    },
    utils::HEADER_CONFIG_API_PROXY_REVISION,
};
use std::{path::Path, sync::Arc};

pub(in crate::api::endpoints) async fn intern_save_config_api_proxy(
    backup_dir: &str,
    api_proxy: &ApiProxyConfigDto,
    file_path: &str,
) -> Option<TuliproxError> {
    match crate::config_loader::save_api_proxy_preserving_env(file_path, backup_dir, api_proxy).await {
        Ok(()) => {}
        Err(err) => {
            error!("Failed to save api-proxy.yml {err}");
            return Some(err);
        }
    }
    None
}

/// Reads `api-proxy.yml` for a config response.
///
/// `permissions: None` means the caller is unauthenticated because the Web UI has no
/// auth configured; there is no identity to filter for, so the document is returned in
/// full. This matches `get_config_common` for `config.yml`, which already ships the very
/// same servers and users to the same caller. Filtering with an empty permission set
/// would strip every server and user and leave the Web UI with a config it cannot save
/// back.
pub(super) async fn get_config_api_proxy_config_common(
    app_state: &Arc<AppState>,
    permissions: Option<PermissionSet>,
) -> axum::response::Response {
    let paths = app_state.app_config.paths.load();
    let api_proxy_file_path = paths.api_proxy_file_path.clone();
    let revision = match read_file_revision(&api_proxy_file_path).await {
        Ok(revision) => revision,
        Err(err) => {
            error!("Failed to read revision for api-proxy.yml '{api_proxy_file_path}': {err}");
            return internal_server_error!();
        }
    };
    // Duplicate-tolerant on purpose: the UI must load the users that
    // carry a pre-existing duplicate so an admin can repair them.
    // Saves stay strict through the candidate validation.
    match read_api_proxy_file_with_templates_allowing_duplicate_subsonic_passwords(
        api_proxy_file_path.as_str(),
        true,
        app_state.app_config.api_proxy.load().as_ref().and_then(|config| config.templates.as_deref()),
    ) {
        Ok(Some(mut api_proxy_dto)) => {
            if let Some(permissions) = permissions {
                filter_api_proxy_by_permissions(&mut api_proxy_dto, permissions);
            }
            let response = axum::response::Json(api_proxy_dto).into_response();
            response_with_revision_header(response, HEADER_CONFIG_API_PROXY_REVISION, &revision)
        }
        Ok(None) => {
            error!("Failed to read api proxy config");
            internal_server_error!()
        }
        Err(err) => {
            error!("Failed to read api proxy config: {err}");
            internal_server_error!()
        }
    }
}

pub(super) async fn get_config_api_proxy_config_public(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    get_config_api_proxy_config_common(&app_state, None).await
}

pub(super) async fn save_config_api_proxy_config(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Json(mut req_api_proxy): axum::extract::Json<ApiProxyConfigDto>,
) -> impl IntoResponse + Send {
    let (api_proxy_file_path, backup_dir) = {
        let paths = app_state.app_config.paths.load();
        let config = app_state.app_config.config.load();
        (paths.api_proxy_file_path.clone(), config.get_backup_dir().to_string())
    };
    let _lock = app_state.app_config.file_locks.write_lock(Path::new(&api_proxy_file_path)).await;

    let current_revision = match read_file_revision(&api_proxy_file_path).await {
        Ok(revision) => revision,
        Err(err) => {
            error!("Failed to read revision for api-proxy.yml '{api_proxy_file_path}': {err}");
            return internal_server_error!();
        }
    };
    if let Some(response) =
        require_matching_revision(&headers, &current_revision, HEADER_CONFIG_API_PROXY_REVISION, "api-proxy.yml")
    {
        return response;
    }

    for server_info in &mut req_api_proxy.server {
        if !server_info.validate() {
            return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": "Invalid content"})))
                .into_response();
        }
    }

    // TODO if hot reload is on, it is loaded twice, avoid this
    // Build the updated config without mutating global state yet
    let base = app_state.app_config.api_proxy.load().as_deref().cloned().unwrap_or_default();
    let updated_api_proxy = ApiProxyConfig {
        use_user_db: req_api_proxy.use_user_db,
        server: req_api_proxy.server.iter().map(Into::into).collect(),
        auth_error_status: req_api_proxy.auth_error_status,
        credential_generation: req_api_proxy.credential_generation.clone(),
        ..base
    };

    // Full-config validation: catches duplicate server names, duplicate usernames/tokens
    // and users referencing missing servers, which per-row validate() cannot see.
    // The DTO pass tolerates a duplicate the live config already carries;
    // the candidate validation below decides with the repair rule.
    let stored_plans = updated_api_proxy.plans.clone();
    let mut updated_api_proxy_dto = ApiProxyConfigDto::from(&updated_api_proxy);
    if let Err(err) = updated_api_proxy_dto
        .prepare_with_templates_allowing_duplicate_subsonic_passwords(updated_api_proxy.templates.as_deref())
    {
        return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()}))).into_response();
    }

    // Plans live in plans.yml, so re-inject them (the DTO round-trip drops them).
    let mut stored_api_proxy =
        ApiProxyConfig::from_dto_with_templates(&updated_api_proxy_dto, updated_api_proxy.templates.clone());
    stored_api_proxy.set_plans(stored_plans);

    // Validate before persistence: a rejected candidate leaves the
    // file and the live config untouched.
    if let Err(err) = app_state.app_config.validate_api_proxy_candidate(&stored_api_proxy) {
        return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()}))).into_response();
    }

    if let Some(err) = intern_save_config_api_proxy(&backup_dir, &updated_api_proxy_dto, &api_proxy_file_path).await {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
            .into_response();
    }
    // Persist succeeded — now update in‑memory state with the prepared config.
    if let Err(err) = app_state.app_config.set_api_proxy(stored_api_proxy) {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
            .into_response();
    }
    app_state.subsonic_users.sync_from_config(&app_state.app_config);
    crate::api::api_utils::sync_tp_bindings_with_config(&app_state).await;

    let updated_revision = match read_file_revision(&api_proxy_file_path).await {
        Ok(revision) => revision,
        Err(err) => {
            error!("Failed to read updated revision for api-proxy.yml '{api_proxy_file_path}': {err}");
            return internal_server_error!();
        }
    };
    response_with_revision_header(StatusCode::OK.into_response(), HEADER_CONFIG_API_PROXY_REVISION, &updated_revision)
}

pub(super) async fn get_config_api_proxy_config(
    AuthBearer(token): AuthBearer,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    let Some(permissions) = decode_permissions(&app_state, &token).await else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    if !has_any_permission(permissions, &[Permission::ConfigRead, Permission::UserRead, Permission::UserWrite]) {
        return axum::http::StatusCode::FORBIDDEN.into_response();
    }

    get_config_api_proxy_config_common(&app_state, Some(permissions)).await
}
