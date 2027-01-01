use super::{
    build_panel_url, build_player_api_action_url, extract_account_creds_from_input, extract_stringish,
    extract_username_password_from_json, first_json_object, normalize_panel_expire, panel_get_json, parse_boolish,
    resolve_query_params, user_api_get_json, validate_account_info_params, validate_client_adult_content_params,
    validate_client_info_params, validate_client_new_params, validate_client_renew_params, PanelApiTimeContext,
};
use crate::{
    api::model::AppState,
    model::{ConfigInput, InputSource, PanelApiConfig, ProxyRoute, ProxySnapshot},
    utils::debug_if_enabled,
};
use chrono_tz::Tz;
use shared::{
    error::TuliproxError,
    model::ProxyUserStatus,
    utils::{
        get_base_url_from_str, get_credentials_from_url_str, get_i64_from_serde_value, get_string_from_serde_value,
        get_u16_from_serde_value, get_u32_from_serde_value, sanitize_sensitive_info,
    },
};
use std::sync::Arc;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct PanelClientInfo {
    pub(super) exp_date: Option<i64>,
    pub(super) max_connections: Option<u16>,
    pub(super) active_connections: Option<u32>,
    pub(super) status: Option<ProxyUserStatus>,
}

#[derive(Debug, Clone)]
pub(super) struct UserApiAccountInfo {
    pub(super) exp_date: Option<i64>,
    pub(super) max_connections: Option<u16>,
    pub(super) active_connections: Option<u32>,
    pub(super) server_now_ts: Option<i64>,
    pub(super) server_tz: Option<Tz>,
}

pub(super) fn build_user_api_account_info_input_source(
    input: &ConfigInput,
    snapshot: Option<&ProxySnapshot>,
    username: &str,
    password: &str,
) -> Result<InputSource, TuliproxError> {
    let url = build_player_api_action_url(input.url.as_str(), username, password, "account_info").ok_or_else(|| {
        TuliproxError::ConfigPanelApi(format!(
            "panel_api: invalid user_api base_url: {}",
            sanitize_sensitive_info(input.url.as_str())
        ))
    })?;

    InputSource::for_request_url_in(input, url.to_string(), snapshot)
}

pub(super) async fn panel_client_new(
    app_state: &AppState,
    cfg: &PanelApiConfig,
    route: &ProxyRoute,
) -> Result<(String, String, Option<String>), TuliproxError> {
    validate_client_new_params(&cfg.query_parameter.client_new)?;
    let params = resolve_query_params(&cfg.query_parameter.client_new, cfg.api_key.as_deref(), None)?;
    let url = build_panel_url(cfg.url.as_ref(), &params)?;
    let json = panel_get_json(app_state, route, url).await?;
    let Some(obj) = first_json_object(&json) else {
        return Err(TuliproxError::ConfigPanelApi(
            "panel_api: client_new response is not a JSON object/array".to_string(),
        ));
    };
    let status_ok = obj.get("status").is_some_and(parse_boolish);
    if !status_ok {
        return Err(TuliproxError::ConfigPanelApi("panel_api: client_new status=false".to_string()));
    }
    if let Some((u, p)) = extract_username_password_from_json(obj) {
        return Ok((u, p, None));
    }
    if let Some(url_str) = obj.get("url").and_then(|v| v.as_str()) {
        if let (Some(u), Some(p)) = get_credentials_from_url_str(url_str) {
            let base = get_base_url_from_str(url_str);
            return Ok((u, p, base));
        }
    }
    Err(TuliproxError::ConfigPanelApi(
        "panel_api: client_new response missing username/password (and no parsable url)".to_string(),
    ))
}

pub(super) async fn panel_client_renew(
    app_state: &AppState,
    cfg: &PanelApiConfig,
    route: &ProxyRoute,
    username: &str,
    password: &str,
) -> Result<(), TuliproxError> {
    validate_client_renew_params(&cfg.query_parameter.client_renew)?;
    let params =
        resolve_query_params(&cfg.query_parameter.client_renew, cfg.api_key.as_deref(), Some((username, password)))?;
    let url = build_panel_url(cfg.url.as_ref(), &params)?;
    let json = panel_get_json(app_state, route, url).await?;
    let Some(obj) = first_json_object(&json) else {
        return Err(TuliproxError::ConfigPanelApi(
            "panel_api: client_renew response is not a JSON object/array".to_string(),
        ));
    };
    let status_ok = obj.get("status").is_some_and(parse_boolish);
    if !status_ok {
        return Err(TuliproxError::ConfigPanelApi("panel_api: client_renew status=false".to_string()));
    }
    Ok(())
}

fn parse_proxy_user_status(value: &serde_json::Value) -> Option<ProxyUserStatus> {
    let raw = value.as_str()?.trim();
    if raw.eq_ignore_ascii_case("active") {
        Some(ProxyUserStatus::Active)
    } else if raw.eq_ignore_ascii_case("expired") {
        Some(ProxyUserStatus::Expired)
    } else if raw.eq_ignore_ascii_case("banned") {
        Some(ProxyUserStatus::Banned)
    } else if raw.eq_ignore_ascii_case("trial") {
        Some(ProxyUserStatus::Trial)
    } else if raw.eq_ignore_ascii_case("disabled") {
        Some(ProxyUserStatus::Disabled)
    } else if raw.eq_ignore_ascii_case("pending") {
        Some(ProxyUserStatus::Pending)
    } else {
        None
    }
}

async fn fetch_panel_client_info_json(
    app_state: &AppState,
    cfg: &PanelApiConfig,
    route: &ProxyRoute,
    username: &str,
    password: &str,
) -> Result<serde_json::Value, TuliproxError> {
    validate_client_info_params(&cfg.query_parameter.client_info)?;
    let params =
        resolve_query_params(&cfg.query_parameter.client_info, cfg.api_key.as_deref(), Some((username, password)))?;
    let url = build_panel_url(cfg.url.as_ref(), &params)?;
    panel_get_json(app_state, route, url).await
}

fn validated_client_info_object(
    json: &serde_json::Value,
) -> Result<&serde_json::Map<String, serde_json::Value>, TuliproxError> {
    let Some(obj) = first_json_object(json) else {
        return Err(TuliproxError::ConfigPanelApi(
            "panel_api: client_info response is not a JSON object/array".to_string(),
        ));
    };
    let status_ok = obj.get("status").is_some_and(|v| parse_boolish(v) || parse_proxy_user_status(v).is_some());
    if !status_ok {
        return Err(TuliproxError::ConfigPanelApi("panel_api: client_info status=false".to_string()));
    }
    Ok(obj)
}

pub(super) fn parse_panel_client_info(
    json: &serde_json::Value,
    time_ctx: Option<&PanelApiTimeContext>,
) -> Result<PanelClientInfo, TuliproxError> {
    let obj = validated_client_info_object(json)?;
    let exp_date = obj
        .get("expire")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|value| normalize_panel_expire(value, time_ctx));
    let max_connections = obj.get("max_connections").and_then(get_u16_from_serde_value);
    let active_connections =
        obj.get("active_cons").or_else(|| obj.get("active_connections")).and_then(get_u32_from_serde_value);
    let status = obj
        .get("account_status")
        .or_else(|| obj.get("user_status"))
        .or_else(|| obj.get("status"))
        .and_then(parse_proxy_user_status);
    Ok(PanelClientInfo { exp_date, max_connections, active_connections, status })
}

pub(super) async fn panel_client_info_raw(
    app_state: &AppState,
    cfg: &PanelApiConfig,
    route: &ProxyRoute,
    username: &str,
    password: &str,
) -> Result<Option<String>, TuliproxError> {
    let json = fetch_panel_client_info_json(app_state, cfg, route, username, password).await?;
    let obj = validated_client_info_object(&json)?;
    let expire = obj.get("expire").and_then(|v| v.as_str()).unwrap_or_default().trim().to_string();
    if expire.is_empty() {
        Ok(None)
    } else {
        Ok(Some(expire))
    }
}

pub(super) async fn panel_client_info(
    app_state: &AppState,
    cfg: &PanelApiConfig,
    route: &ProxyRoute,
    username: &str,
    password: &str,
    time_ctx: Option<&PanelApiTimeContext>,
) -> Result<PanelClientInfo, TuliproxError> {
    let json = fetch_panel_client_info_json(app_state, cfg, route, username, password).await?;
    parse_panel_client_info(&json, time_ctx)
}

pub(super) fn parse_user_api_account_info(json: &serde_json::Value) -> UserApiAccountInfo {
    let user_info = json.get("user_info");
    let exp_date = user_info.and_then(|v| v.get("exp_date")).and_then(get_i64_from_serde_value);
    let max_connections = user_info.and_then(|v| v.get("max_connections")).and_then(get_u16_from_serde_value);
    let active_connections = user_info
        .and_then(|v| v.get("active_cons").or_else(|| v.get("active_connections")))
        .and_then(get_u32_from_serde_value);
    let server_now_ts = json.get("server_info").and_then(|v| v.get("timestamp_now")).and_then(get_i64_from_serde_value);
    let server_tz = json
        .get("server_info")
        .and_then(|v| v.get("timezone"))
        .and_then(get_string_from_serde_value)
        .and_then(|tz| tz.parse::<Tz>().ok());

    UserApiAccountInfo { exp_date, max_connections, active_connections, server_now_ts, server_tz }
}

pub(super) async fn fetch_root_user_api_info(
    app_state: &Arc<AppState>,
    input: &ConfigInput,
) -> Result<Option<UserApiAccountInfo>, TuliproxError> {
    let Some((username, password)) = extract_account_creds_from_input(input) else {
        return Ok(None);
    };

    let input_source = build_user_api_account_info_input_source(
        input,
        Some(&app_state.http_clients.proxy_manager.snapshot()),
        username.as_ref(),
        password.as_ref(),
    )?;

    let json = match user_api_get_json(app_state, &input_source).await {
        Ok(json) => json,
        Err(err) => {
            debug_if_enabled!(
                "panel_api user_api account_info failed for {}: {}",
                sanitize_sensitive_info(&input.name),
                sanitize_sensitive_info(&err.to_string())
            );
            return Ok(None);
        }
    };

    Ok(Some(parse_user_api_account_info(&json)))
}

pub(super) async fn panel_account_info(
    app_state: &AppState,
    cfg: &PanelApiConfig,
    route: &ProxyRoute,
    creds: Option<(&str, &str)>,
) -> Result<Option<String>, TuliproxError> {
    if cfg.query_parameter.account_info.is_empty() {
        return Ok(None);
    }
    validate_account_info_params(&cfg.query_parameter.account_info)?;
    let params = resolve_query_params(&cfg.query_parameter.account_info, cfg.api_key.as_deref(), creds)?;
    let url = build_panel_url(cfg.url.as_ref(), &params)?;
    let json = panel_get_json(app_state, route, url).await?;
    let Some(obj) = first_json_object(&json) else {
        return Err(TuliproxError::ConfigPanelApi(
            "panel_api: account_info response is not a JSON object/array".to_string(),
        ));
    };
    let status_ok = obj.get("status").is_some_and(parse_boolish);
    if !status_ok {
        return Err(TuliproxError::ConfigPanelApi("panel_api: account_info status=false".to_string()));
    }
    let Some(credits) = obj.get("credits").and_then(extract_stringish) else {
        return Err(TuliproxError::ConfigPanelApi("panel_api: account_info response missing credits".to_string()));
    };
    Ok(Some(credits))
}

pub(super) async fn panel_client_adult_content(
    app_state: &AppState,
    cfg: &PanelApiConfig,
    route: &ProxyRoute,
    creds: Option<(&str, &str)>,
) -> Result<(), TuliproxError> {
    if cfg.query_parameter.client_adult_content.is_empty() {
        return Ok(());
    }
    validate_client_adult_content_params(&cfg.query_parameter.client_adult_content)?;
    let params = resolve_query_params(&cfg.query_parameter.client_adult_content, cfg.api_key.as_deref(), creds)?;
    let url = build_panel_url(cfg.url.as_ref(), &params)?;
    let json = panel_get_json(app_state, route, url).await?;
    let Some(obj) = first_json_object(&json) else {
        return Err(TuliproxError::ConfigPanelApi(
            "panel_api: client_adult_content response is not a JSON object/array".to_string(),
        ));
    };
    let status_ok = obj.get("status").is_some_and(parse_boolish);
    if !status_ok {
        return Err(TuliproxError::ConfigPanelApi("panel_api: client_adult_content status=false".to_string()));
    }
    Ok(())
}
