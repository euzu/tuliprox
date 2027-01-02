use crate::{
    api::{api_utils::internal_server_error, model::AppState},
    iptv::xtream::{get_xtream_stream_url_base, xtream_login},
    model::InputSource,
};
use axum::{
    http::{header::CACHE_CONTROL, HeaderValue, StatusCode},
    response::IntoResponse,
};
use log::error;
use serde_json::json;
use shared::{
    error::TuliproxError,
    model::{InputFetchMethod, ProviderAccountInfoDto, XtreamLoginRequest},
    utils::{parse_provider_scheme_url_parts, PROVIDER_SCHEME_PREFIX},
};
use std::{collections::HashMap, sync::Arc};

pub(super) async fn get_xtream_login_info(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    axum::extract::Json(request): axum::extract::Json<XtreamLoginRequest>,
) -> impl IntoResponse + Send {
    if request.url.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": "URL is required"}))).into_response();
    }
    if request.username.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": "Username is required"}))).into_response();
    }
    if request.password.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": "Password is required"}))).into_response();
    }

    let providers = {
        let sources = app_state.app_config.sources.load();
        sources.provider.clone()
    };
    let input_source = match build_xtream_login_input_source(&request, &providers) {
        Ok(input_source) => input_source,
        Err(err) => {
            error!("Failed to prepare xtream login request: {err}");
            return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()}))).into_response();
        }
    };
    let snapshot = app_state.http_clients.proxy_manager.snapshot();
    let Ok(route) = xtream_login_route(&snapshot, input_source.provider.as_ref()) else {
        return internal_server_error!();
    };
    // Bind the route to the source: a retried attempt that rebuilds the client for a DNS
    // override keeps the proxy the login was routed through.
    let input_source = input_source.with_route(Some(&route));
    match xtream_login(
        &app_state.app_config,
        &route.clients.default,
        &app_state.event_manager,
        &input_source,
        &request.username,
    )
    .await
    {
        Ok(login_info) => axum::Json(login_info.unwrap_or_default()).into_response(),
        Err(err) => {
            error!("Failed to get xtream login info: {err}");
            (StatusCode::BAD_GATEWAY, axum::Json(json!({"error": "Failed to get Xtream login info"}))).into_response()
        }
    }
}

/// Route of a login request. A login has no configured input, so a `provider://` url can only be
/// routed by a provider assignment; every other url takes the global route.
pub(super) fn xtream_login_route(
    snapshot: &crate::model::ProxySnapshot,
    provider: Option<&Arc<crate::model::ConfigProvider>>,
) -> Result<crate::model::ProxyRoute, TuliproxError> {
    match provider {
        Some(provider) => snapshot.route_for_provider(provider.name.as_ref()),
        None => snapshot.route(crate::model::ProxySelection::Default),
    }
}

pub(super) fn build_xtream_login_input_source(
    request: &XtreamLoginRequest,
    providers: &[Arc<crate::model::ConfigProvider>],
) -> Result<InputSource, TuliproxError> {
    let url = request.url.trim();
    let provider = if url.starts_with(PROVIDER_SCHEME_PREFIX) {
        let (provider_name, _) = parse_provider_scheme_url_parts(url)?;
        let request_provider = request.providers.as_ref().and_then(|request_providers| {
            request_providers
                .iter()
                .find(|provider| provider.name.as_ref() == provider_name)
                .map(crate::model::ConfigProvider::from)
                .map(Arc::new)
        });
        Some(
            request_provider
                .into_iter()
                .chain(providers.iter().cloned())
                .find(|provider| provider.name.as_ref() == provider_name)
                .ok_or_else(|| {
                    TuliproxError::ConfigInput(format!("Provider config for '{provider_name}' not found"))
                })?,
        )
    } else {
        None
    };

    Ok(InputSource {
        name: "xtream_login".into(),
        url: get_xtream_stream_url_base(url, &request.username, &request.password),
        provider,
        username: Some(request.username.clone()),
        password: Some(request.password.clone()),
        method: InputFetchMethod::GET,
        headers: HashMap::new(),
        route: crate::model::InputRoute::default(),
    })
}

pub(super) async fn get_provider_account_info(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    let snapshot = app_state.provider_account_info.snapshot();
    let entries: Vec<ProviderAccountInfoDto> = snapshot
        .iter()
        .map(|((input_name, account_name), record)| ProviderAccountInfoDto {
            input_name: input_name.clone(),
            account_name: account_name.clone(),
            status: record.status,
            exp_date: record.exp_date,
            max_connections: record.max_connections,
            active_connections: record.active_connections,
            source: record.source,
            observed_at: record.observed_at,
            last_check_at: record.last_check_at,
            last_check_error: record.last_check_error.clone(),
        })
        .collect();
    let mut response = axum::Json(entries).into_response();
    response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    response
}
