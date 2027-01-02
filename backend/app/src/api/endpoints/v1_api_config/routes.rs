use super::{
    api_proxy::{get_config_api_proxy_config, get_config_api_proxy_config_public, save_config_api_proxy_config},
    main_config::{config, config_unprotected, save_config_main},
    messaging_test::test_messaging,
    plans::{get_config_plans, get_config_plans_unprotected, save_config_plans},
    provider::{get_provider_account_info, get_xtream_login_info},
    sources_config::{config_batch_content, save_config_sources},
};
use crate::api::{auth_middleware::permission_layer, model::AppState};
use axum::Router;
use shared::model::permission::Permission;
use std::sync::Arc;

pub fn v1_api_config_register(router: Router<Arc<AppState>>) -> axum::Router<Arc<AppState>> {
    router
        .route("/config", axum::routing::get(config_unprotected))
        .route("/config/batchContent/{input_id}", axum::routing::get(config_batch_content))
        .route("/config/xtream/login-info", axum::routing::post(get_xtream_login_info))
        .route("/config/provider-account-info", axum::routing::get(get_provider_account_info))
        .route("/config/main", axum::routing::post(save_config_main))
        .route("/config/sources", axum::routing::post(save_config_sources))
        .route(
            "/config/apiproxy",
            axum::routing::get(get_config_api_proxy_config_public).put(save_config_api_proxy_config),
        )
        .route("/config/plans", axum::routing::get(get_config_plans_unprotected).put(save_config_plans))
}
pub fn v1_api_config_register_with_permissions(app_state: &Arc<AppState>) -> Router<Arc<AppState>> {
    let base_read = Router::new()
        .route("/config", axum::routing::get(config))
        .route("/config/apiproxy", axum::routing::get(get_config_api_proxy_config))
        .route("/config/plans", axum::routing::get(get_config_plans));

    // 2. Source Domain (Read & Write)
    let source_read = Router::new()
        .route("/config/batchContent/{input_id}", axum::routing::get(config_batch_content))
        .route("/config/xtream/login-info", axum::routing::post(get_xtream_login_info))
        .route("/config/provider-account-info", axum::routing::get(get_provider_account_info))
        .layer(permission_layer!(app_state, Permission::SourceRead));

    let source_write = Router::new()
        .route("/config/sources", axum::routing::post(save_config_sources))
        .layer(permission_layer!(app_state, Permission::SourceWrite));

    let config_write = Router::new()
        .route("/config/messaging/test", axum::routing::post(test_messaging))
        .route("/config/main", axum::routing::post(save_config_main))
        .route("/config/apiproxy", axum::routing::put(save_config_api_proxy_config))
        .route("/config/plans", axum::routing::put(save_config_plans))
        .layer(permission_layer!(app_state, Permission::ConfigWrite));

    Router::new().merge(base_read).merge(source_read).merge(source_write).merge(config_write)
}
