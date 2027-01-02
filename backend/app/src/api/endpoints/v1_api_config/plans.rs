use super::permissions::{decode_permissions, has_any_permission};
use crate::{
    api::{api_utils::internal_server_error, model::AppState},
    auth::AuthBearer,
    config_loader::{plans_file_path, read_plans_file, save_plans},
    model::UserPlan,
};
use axum::{http::StatusCode, response::IntoResponse};
use log::error;
use serde_json::json;
use shared::{
    error::TuliproxError,
    model::{permission::Permission, PlansConfigDto},
};
use std::{path::Path, sync::Arc};

fn get_config_plans_dto(app_state: &Arc<AppState>) -> Result<PlansConfigDto, TuliproxError> {
    let plans_path = {
        let paths = app_state.app_config.paths.load();
        plans_file_path(paths.api_proxy_file_path.as_str())
    };
    let plans_path_str = plans_path.to_string_lossy().to_string();
    match read_plans_file(&plans_path_str, true) {
        Ok(Some(dto)) => Ok(dto),
        Ok(None) => Ok(PlansConfigDto::default()),
        Err(err) => {
            error!("Failed to read plans config: {err}");
            Err(err)
        }
    }
}

pub(super) async fn get_config_plans(
    AuthBearer(token): AuthBearer,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    let Some(permissions) = decode_permissions(&app_state, &token).await else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    if !has_any_permission(permissions, &[Permission::ConfigRead, Permission::UserRead, Permission::UserWrite]) {
        return axum::http::StatusCode::FORBIDDEN.into_response();
    }
    match get_config_plans_dto(&app_state) {
        Ok(dto) => axum::response::Json(dto).into_response(),
        Err(_) => internal_server_error!(),
    }
}

pub(super) async fn get_config_plans_unprotected(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    match get_config_plans_dto(&app_state) {
        Ok(dto) => axum::response::Json(dto).into_response(),
        Err(_) => internal_server_error!(),
    }
}

pub(super) async fn save_config_plans(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    axum::extract::Json(mut req_plans): axum::extract::Json<PlansConfigDto>,
) -> impl IntoResponse + Send {
    if let Err(err) = req_plans.prepare() {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()}))).into_response();
    }
    let (api_proxy_file_path, plans_path_str, backup_dir) = {
        let paths = app_state.app_config.paths.load();
        let config = app_state.app_config.config.load();
        (
            paths.api_proxy_file_path.clone(),
            plans_file_path(paths.api_proxy_file_path.as_str()).to_string_lossy().to_string(),
            config.get_backup_dir().to_string(),
        )
    };
    // Lock order is api-proxy first, then plans. Holding the api-proxy
    // mutation lock from the candidate build through the publication
    // keeps a concurrent user save or delete from publishing in
    // between and getting overwritten by this save.
    let _api_proxy_lock = app_state.app_config.file_locks.write_lock(Path::new(&api_proxy_file_path)).await;
    let _lock = app_state.app_config.file_locks.write_lock(Path::new(&plans_path_str)).await;
    // Re-resolve users against the new plans without a restart. Build
    // and validate the candidate before the plans file is written, so
    // a rejection leaves persistence and the live config untouched.
    // Plans do not touch music passwords, so a duplicate carried from
    // startup passes the repair rule and cannot fail the save.
    let updated = app_state.app_config.api_proxy.load().as_deref().map(|api_proxy| {
        let mut updated = api_proxy.clone();
        let plans = req_plans.plans.iter().map(|plan| Arc::new(UserPlan::from(plan))).collect();
        updated.set_plans(plans);
        updated
    });
    if let Some(updated) = &updated {
        if let Err(err) = app_state.app_config.validate_api_proxy_candidate(updated) {
            return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()}))).into_response();
        }
    }
    if let Err(err) = save_plans(&plans_path_str, &backup_dir, &req_plans).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()}))).into_response();
    }
    if let Some(updated) = updated {
        if let Err(err) = app_state.app_config.set_api_proxy(updated) {
            return (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()}))).into_response();
        }
    }
    StatusCode::OK.into_response()
}
