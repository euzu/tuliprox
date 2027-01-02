use crate::too_many_attempts;
use arc_swap::ArcSwapOption;
use axum::response::IntoResponse;
use log::debug;
use shared::utils::sanitize_sensitive_info;
use std::{sync::Arc, time::Duration};
use tuliprox_core::model::{AppConfig, ProxyUserPermissionDenyReason};
use tuliprox_repository::{
    evaluate_network_access, log_network_access_allowed_geoip_unavailable, log_network_access_denied, GeoIp,
    NetworkAccessDecision, NetworkAccessDenyReason,
};

#[derive(Debug, Clone)]
pub enum PermissionDenyReason {
    Expired,
    Disabled,
    Banned,
    Inactive,
}

impl From<ProxyUserPermissionDenyReason> for PermissionDenyReason {
    fn from(reason: ProxyUserPermissionDenyReason) -> Self {
        match reason {
            ProxyUserPermissionDenyReason::Expired | ProxyUserPermissionDenyReason::ExpiredStatus => {
                PermissionDenyReason::Expired
            }
            ProxyUserPermissionDenyReason::Disabled => PermissionDenyReason::Disabled,
            ProxyUserPermissionDenyReason::Banned => PermissionDenyReason::Banned,
            ProxyUserPermissionDenyReason::Inactive
            | ProxyUserPermissionDenyReason::UnresolvedPlan
            | ProxyUserPermissionDenyReason::InvalidFilter => PermissionDenyReason::Inactive,
        }
    }
}

#[derive(Debug)]
pub enum ApiUserAuthError {
    AuthFailed,
    /// Too many failed lookups; the wait before the next one counts.
    Throttled(Duration),
    PermissionDenied(PermissionDenyReason),
    NetworkDenied(NetworkAccessDenyReason),
}

impl std::fmt::Display for ApiUserAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiUserAuthError::AuthFailed => write!(f, "Authentication failed"),
            ApiUserAuthError::Throttled(_) => write!(f, "Too many failed sign-ins"),
            ApiUserAuthError::PermissionDenied(reason) => match reason {
                PermissionDenyReason::Expired => write!(f, "User access denied, expired"),
                PermissionDenyReason::Disabled => write!(f, "User access denied, status disabled"),
                PermissionDenyReason::Banned => write!(f, "User access denied, status banned"),
                PermissionDenyReason::Inactive => write!(f, "User access denied, status inactive"),
            },
            ApiUserAuthError::NetworkDenied(reason) => match reason {
                NetworkAccessDenyReason::NoCidrMatch => write!(f, "Network access denied, no CIDR match"),
                NetworkAccessDenyReason::NoCountryMatch => write!(f, "Network access denied, no country match"),
                NetworkAccessDenyReason::GeoIpUnavailable => write!(f, "Network access denied, GeoIP unavailable"),
                NetworkAccessDenyReason::CountryUnknown => write!(f, "Network access denied, country unknown"),
                NetworkAccessDenyReason::MalformedClientIp => write!(f, "Network access denied, malformed client IP"),
            },
        }
    }
}

impl ApiUserAuthError {
    /// Returns a player-endpoint compatible response with configured auth error status and empty body.
    /// This is used by proxy player endpoints (m3u, xtream, xmltv, etc.) where external players
    /// expect empty responses with HTTP status codes only.
    pub fn into_player_response(self, auth_error_status: axum::http::StatusCode) -> axum::response::Response {
        let status = match &self {
            ApiUserAuthError::Throttled(retry_after) => return too_many_attempts(*retry_after),
            ApiUserAuthError::AuthFailed => auth_error_status,
            ApiUserAuthError::PermissionDenied(_) | ApiUserAuthError::NetworkDenied(_) => {
                axum::http::StatusCode::FORBIDDEN
            }
        };
        status.into_response()
    }
}

#[derive(Debug)]
pub struct ApiUserContext {
    pub user: Arc<tuliprox_core::model::ProxyUserCredentials>,
    pub target: Arc<tuliprox_core::model::ConfigTarget>,
    pub fingerprint: crate::Fingerprint,
}

/// The address a network check runs on: the trusted client address, empty when the
/// forwarding headers prove none. An empty address denies like a malformed one.
fn checked_addr(fingerprint: &crate::Fingerprint) -> String {
    fingerprint.trusted_ip.map_or_else(String::new, |ip| ip.to_string())
}

fn checked_addr_for_log(checked: &str) -> &str {
    if checked.is_empty() {
        "unknown"
    } else {
        checked
    }
}

/// Checks only network access (no permission check) and returns the user
/// for this request, with the proxy mode for the client address applied.
/// Used by stream endpoints where permission check must happen later with
/// full stream info for `admission_failure_response`.
pub fn check_network_access_only(
    user: &Arc<tuliprox_core::model::ProxyUserCredentials>,
    fingerprint: &crate::Fingerprint,
    app_config: &Arc<AppConfig>,
    geoip: &Arc<ArcSwapOption<GeoIp>>,
) -> Result<Arc<tuliprox_core::model::ProxyUserCredentials>, ApiUserAuthError> {
    let geoip_unavailable_policy = app_config.get_geoip_unavailable_policy();
    let checked = checked_addr(fingerprint);
    match evaluate_network_access(user, &checked, geoip, geoip_unavailable_policy) {
        NetworkAccessDecision::Allowed => Ok(user.with_effective_proxy(fingerprint.trusted_ip)),
        NetworkAccessDecision::AllowedGeoIpUnavailable => {
            log_network_access_allowed_geoip_unavailable(&user.username, checked_addr_for_log(&checked));
            Ok(user.with_effective_proxy(fingerprint.trusted_ip))
        }
        NetworkAccessDecision::Denied(reason) => {
            log_network_access_denied(&user.username, checked_addr_for_log(&checked), reason.as_str());
            Err(ApiUserAuthError::NetworkDenied(reason))
        }
    }
}

/// Checks network access without logging. Used for high-frequency polling endpoints
/// (e.g., `HDHomeRun` `lineup_status`) where repeated log output would be noisy.
pub fn try_check_network_access_only(
    user: &Arc<tuliprox_core::model::ProxyUserCredentials>,
    fingerprint: &crate::Fingerprint,
    app_config: &Arc<AppConfig>,
    geoip: &Arc<ArcSwapOption<GeoIp>>,
) -> Result<Arc<tuliprox_core::model::ProxyUserCredentials>, ApiUserAuthError> {
    let geoip_unavailable_policy = app_config.get_geoip_unavailable_policy();
    let checked = checked_addr(fingerprint);
    match evaluate_network_access(user, &checked, geoip, geoip_unavailable_policy) {
        NetworkAccessDecision::Allowed | NetworkAccessDecision::AllowedGeoIpUnavailable => {
            Ok(user.with_effective_proxy(fingerprint.trusted_ip))
        }
        NetworkAccessDecision::Denied(reason) => Err(ApiUserAuthError::NetworkDenied(reason)),
    }
}

pub fn resolve_api_user_context(
    user: &Arc<tuliprox_core::model::ProxyUserCredentials>,
    target: Arc<tuliprox_core::model::ConfigTarget>,
    fingerprint: crate::Fingerprint,
    app_config: &Arc<AppConfig>,
    geoip: &Arc<ArcSwapOption<GeoIp>>,
) -> Result<ApiUserContext, ApiUserAuthError> {
    // Permission check
    if let Some(reason) = user.permission_denied_reason(app_config) {
        debug!("User access denied for {}: {:?}", sanitize_sensitive_info(&user.username), reason);
        return Err(ApiUserAuthError::PermissionDenied(reason.into()));
    }

    // Network access check with policy
    let geoip_unavailable_policy = app_config.get_geoip_unavailable_policy();
    let checked = checked_addr(&fingerprint);
    match evaluate_network_access(user, &checked, geoip, geoip_unavailable_policy) {
        NetworkAccessDecision::Allowed => {
            let user = user.with_effective_proxy(fingerprint.trusted_ip);
            Ok(ApiUserContext { user, target, fingerprint })
        }
        NetworkAccessDecision::AllowedGeoIpUnavailable => {
            log_network_access_allowed_geoip_unavailable(&user.username, checked_addr_for_log(&checked));
            let user = user.with_effective_proxy(fingerprint.trusted_ip);
            Ok(ApiUserContext { user, target, fingerprint })
        }
        NetworkAccessDecision::Denied(reason) => {
            log_network_access_denied(&user.username, checked_addr_for_log(&checked), reason.as_str());
            Err(ApiUserAuthError::NetworkDenied(reason))
        }
    }
}

/// Checks permission and network access without taking ownership. Used when
/// user/target are needed after the auth check (avoids unnecessary Arc clones).
pub fn check_permission_and_network_access_only(
    user: &Arc<tuliprox_core::model::ProxyUserCredentials>,
    fingerprint: &crate::Fingerprint,
    app_config: &Arc<AppConfig>,
    geoip: &Arc<ArcSwapOption<GeoIp>>,
) -> Result<Arc<tuliprox_core::model::ProxyUserCredentials>, ApiUserAuthError> {
    // Permission check
    if let Some(reason) = user.permission_denied_reason(app_config) {
        debug!("User access denied for {}: {:?}", sanitize_sensitive_info(&user.username), reason);
        return Err(ApiUserAuthError::PermissionDenied(reason.into()));
    }

    // Network access check
    let geoip_unavailable_policy = app_config.get_geoip_unavailable_policy();
    let checked = checked_addr(fingerprint);
    match evaluate_network_access(user, &checked, geoip, geoip_unavailable_policy) {
        NetworkAccessDecision::Allowed => Ok(user.with_effective_proxy(fingerprint.trusted_ip)),
        NetworkAccessDecision::AllowedGeoIpUnavailable => {
            log_network_access_allowed_geoip_unavailable(&user.username, checked_addr_for_log(&checked));
            Ok(user.with_effective_proxy(fingerprint.trusted_ip))
        }
        NetworkAccessDecision::Denied(reason) => {
            log_network_access_denied(&user.username, checked_addr_for_log(&checked), reason.as_str());
            Err(ApiUserAuthError::NetworkDenied(reason))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arc_swap::{ArcSwap, ArcSwapOption};
    use axum::http::{HeaderMap, HeaderValue};
    use shared::model::{ConfigPaths, NetworkAccessDto};
    use std::{net::SocketAddr, sync::Mutex};
    use tuliprox_core::{
        model::{
            AppConfig, Config, FailoverOverrides, MediaToolCapabilities, NetworkAccess, ProxyUserCredentials,
            SourcesConfig, TrustedProxyList,
        },
        utils::FileLockManager,
    };

    // Serializes the test that publishes the process-wide trusted-proxy list.
    static PUBLISH_LOCK: Mutex<()> = Mutex::new(());

    fn test_app_config() -> Arc<AppConfig> {
        Arc::new(AppConfig {
            config: Arc::new(ArcSwap::from_pointee(Config::default())),
            sources: Arc::new(ArcSwap::from_pointee(SourcesConfig::default())),
            hdhomerun: Arc::new(ArcSwapOption::default()),
            plugins: Arc::new(ArcSwapOption::default()),
            api_proxy: Arc::new(ArcSwapOption::default()),
            file_locks: Arc::new(FileLockManager::default()),
            paths: Arc::new(ArcSwap::from_pointee(ConfigPaths {
                home_path: String::new(),
                config_path: String::new(),
                storage_path: String::new(),
                config_file_path: String::new(),
                sources_file_path: String::new(),
                mapping_file_path: None,
                mapping_files_used: None,
                template_file_path: None,
                template_files_used: None,
                failover_file_path: None,
                api_proxy_file_path: String::new(),
                custom_stream_response_path: None,
            })),
            custom_stream_response: Arc::new(ArcSwapOption::default()),
            access_token_secret: [0; 32],
            encrypt_secret: [0; 16],
            media_tools: Arc::new(MediaToolCapabilities::new()),
            failover: Arc::new(ArcSwap::from_pointee(FailoverOverrides::default())),
        })
    }

    fn home_only_user() -> Arc<ProxyUserCredentials> {
        let mut user = ProxyUserCredentials::default();
        user.username = "alice".to_string();
        user.network_access = Some(NetworkAccess::from(&NetworkAccessDto {
            allowed_countries: None,
            allowed_networks: Some(vec!["192.168.0.0/16".to_string()]),
        }));
        Arc::new(user)
    }

    fn fingerprint(peer: &str, headers: &[(&'static str, &'static str)]) -> crate::Fingerprint {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.append(*name, HeaderValue::from_static(value));
        }
        let addr: SocketAddr = peer.parse().unwrap();
        crate::Fingerprint::from_headers_and_addr(&map, addr)
    }

    fn publish(entries: &[&str]) {
        let allowed: Vec<String> = entries.iter().map(std::string::ToString::to_string).collect();
        let access =
            NetworkAccess::from(&NetworkAccessDto { allowed_countries: None, allowed_networks: Some(allowed) });
        tuliprox_core::model::fingerprint::publish_trusted_proxies(TrustedProxyList::from_networks(
            access.allowed_networks,
        ));
    }

    #[test]
    fn network_access_uses_the_trusted_address_only() {
        let _guard = PUBLISH_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let app_config = test_app_config();
        let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
        let user = home_only_user();

        // A direct public peer cannot enter the home network with a faked header.
        publish(&[]);
        let direct = fingerprint("203.0.113.7:5000", &[("x-forwarded-for", "192.168.1.5")]);
        assert_eq!(direct.trusted_ip.map(|ip| ip.to_string()), Some("203.0.113.7".to_string()));
        assert!(matches!(
            check_network_access_only(&user, &direct, &app_config, &geoip),
            Err(ApiUserAuthError::NetworkDenied(NetworkAccessDenyReason::NoCidrMatch))
        ));

        // The same header through a listed proxy counts and passes.
        publish(&["203.0.113.0/24"]);
        let via_proxy = fingerprint("203.0.113.7:5000", &[("x-forwarded-for", "192.168.1.5")]);
        assert_eq!(via_proxy.trusted_ip.map(|ip| ip.to_string()), Some("192.168.1.5".to_string()));
        assert!(check_network_access_only(&user, &via_proxy, &app_config, &geoip).is_ok());

        // A header the server cannot read is not the proxy's own home network address.
        publish(&[]);
        let mut unreadable = HeaderMap::new();
        unreadable.insert("x-forwarded-for", HeaderValue::from_bytes(b"\xc3\xa9").unwrap());
        let unreadable = crate::Fingerprint::from_headers_and_addr(&unreadable, "192.168.1.1:5000".parse().unwrap());
        assert!(matches!(
            check_network_access_only(&user, &unreadable, &app_config, &geoip),
            Err(ApiUserAuthError::NetworkDenied(NetworkAccessDenyReason::MalformedClientIp))
        ));
        publish(&["203.0.113.0/24"]);

        // Contradicting headers through a listed proxy prove no client and deny.
        let contradicted =
            fingerprint("203.0.113.7:5000", &[("x-real-ip", "198.51.100.1"), ("x-forwarded-for", "192.0.2.9")]);
        assert_eq!(contradicted.trusted_ip, None);
        assert!(matches!(
            check_network_access_only(&user, &contradicted, &app_config, &geoip),
            Err(ApiUserAuthError::NetworkDenied(NetworkAccessDenyReason::MalformedClientIp))
        ));

        publish(&[]);
    }
}
