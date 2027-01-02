//! Authentication for /rest calls.
//!
//! Three mechanisms: token+salt against the music secret, a bare apiKey,
//! and legacy plaintext behind its opt-in. The music secret is the per-user
//! `subsonic_password` when set, else the normal password. Credential
//! failures use error 40 or 44 so a wrong guess cannot tell an unknown
//! user from a wrong secret; a valid credential on a denied account uses
//! 50, like the 403 the proxy APIs answer after the password matched.

use super::{params::SubsonicParams, response::SubsonicError};
use crate::{
    api::model::AppState,
    auth::{throttle_address, Fingerprint},
    repository::{
        evaluate_network_access, log_network_access_allowed_geoip_unavailable, log_network_access_denied,
        NetworkAccessDecision,
    },
};
use log::{error, warn};
use md5::Digest;
use shared::utils::sanitize_sensitive_info;
use std::sync::Arc;
use tuliprox_core::{
    model::{ConfigTarget, ProxyUserCredentials, SubsonicConfig},
    utils::constant_time_eq,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthKind {
    /// No credentials needed (getOpenSubsonicExtensions).
    Public,
    /// Token, apiKey or legacy plaintext (when enabled).
    Authenticated,
    /// apiKey only (tokenInfo).
    ApiKeyOnly,
}

#[derive(Debug, Clone)]
pub struct SubsonicUser {
    pub username: String,
    pub credentials: Arc<ProxyUserCredentials>,
    pub target: Arc<ConfigTarget>,
    /// Music state key of the account, from its music id. Accounts
    /// without a music id never reach this struct.
    pub key: String,
    /// Incarnation epoch sampled when the credentials validated.
    /// Handlers commit against this epoch, so work authenticated
    /// before a delete cannot land on a recreated user.
    pub epoch: u64,
}

/// Authenticates one request. The throttle keys on the trusted client
/// address of the fingerprint, with the peer address as fallback.
pub fn authenticate(
    state: &AppState,
    params: &SubsonicParams,
    fingerprint: &Fingerprint,
    config: &SubsonicConfig,
    kind: AuthKind,
) -> Result<SubsonicUser, SubsonicError> {
    let throttle_ip = fingerprint.trusted_addr().to_string();
    let client_ip = throttle_ip.as_str();
    let api_key = params.get("apiKey").filter(|key| !key.is_empty());
    let has_conflict = ["u", "p", "t", "s"].iter().any(|name| params.has(name));
    if let Some(key) = api_key {
        if has_conflict {
            warn!("Subsonic apiKey sent with other credentials from {client_ip}");
            return Err(SubsonicError::multiple_auth_mechanisms());
        }
        return authenticate_api_key(state, fingerprint, client_ip, key);
    }
    if kind == AuthKind::ApiKeyOnly {
        if has_conflict {
            return Err(SubsonicError::invalid_api_key());
        }
        return Err(SubsonicError::missing_parameter("apiKey"));
    }
    authenticate_user(state, params, fingerprint, client_ip, config)
}

/// Scoped throttle keys keep /rest failures out of the web login
/// buckets (and the other way round) on shared addresses.
fn scoped_addr(fingerprint: &Fingerprint) -> String {
    format!("subsonic:{}", throttle_address(fingerprint.trusted_addr()))
}

fn authenticate_api_key(
    state: &AppState,
    fingerprint: &Fingerprint,
    client_ip: &str,
    key: &str,
) -> Result<SubsonicUser, SubsonicError> {
    // The throttle key hashes the key, so the raw secret never sits in the
    // throttle map or a log line.
    let throttle_user = format!("subsonic:apiKey:{}", hex::encode(blake3::hash(key.as_bytes()).as_bytes()));
    let throttle_addr = scoped_addr(fingerprint);
    if state.auth.login_throttle.retry_after_exact(&throttle_user, &throttle_addr).is_some() {
        warn!("Subsonic apiKey throttled from {client_ip}");
        return Err(SubsonicError::invalid_api_key());
    }
    let found: Vec<Arc<ProxyUserCredentials>> =
        state.app_config.api_proxy.load().as_ref().map_or_else(Vec::new, |proxy| {
            proxy
                .user
                .iter()
                .flat_map(|target_user| target_user.credentials.iter())
                .filter(|user| {
                    user.subsonic_password
                        .as_deref()
                        .filter(|secret| !secret.is_empty())
                        .is_some_and(|secret| constant_time_eq(secret.as_bytes(), key.as_bytes()))
                })
                .cloned()
                .collect()
        });
    if found.len() > 1 {
        state.auth.login_throttle.record_failure_exact(&throttle_user, &throttle_addr);
        warn!("Subsonic apiKey matches multiple users from {client_ip}");
        return Err(SubsonicError::invalid_api_key());
    }
    let Some(user) = found.into_iter().next() else {
        state.auth.login_throttle.record_failure_exact(&throttle_user, &throttle_addr);
        warn!("Subsonic apiKey rejected from {client_ip}");
        return Err(SubsonicError::invalid_api_key());
    };
    state.auth.login_throttle.record_success_exact(&throttle_user, &throttle_addr);
    authorize(state, user, fingerprint)
}

fn authenticate_user(
    state: &AppState,
    params: &SubsonicParams,
    fingerprint: &Fingerprint,
    client_ip: &str,
    config: &SubsonicConfig,
) -> Result<SubsonicUser, SubsonicError> {
    let Some(username) = params.get("u").filter(|name| !name.is_empty()) else {
        return Err(SubsonicError::missing_parameter("u"));
    };
    let has_password = params.provided("p");
    let has_token = params.provided("t");
    let has_salt = params.provided("s");
    if !has_password && !has_token && !has_salt {
        return Err(SubsonicError::missing_parameter("p"));
    }
    let throttle_user = format!("subsonic:{username}");
    let throttle_addr = scoped_addr(fingerprint);
    if state.auth.login_throttle.retry_after_exact(&throttle_user, &throttle_addr).is_some() {
        warn!("Subsonic sign-in throttled for '{}' from {client_ip}", sanitize_sensitive_info(username));
        return Err(SubsonicError::wrong_credentials());
    }
    if has_password && (has_token || has_salt) {
        warn!("Subsonic conflicting auth mechanisms for '{}' from {client_ip}", sanitize_sensitive_info(username));
        return Err(SubsonicError::multiple_auth_mechanisms());
    }
    if has_password && !config.legacy_plaintext_auth {
        warn!("Subsonic plaintext auth refused for '{}' from {client_ip}", sanitize_sensitive_info(username));
        return Err(SubsonicError::auth_mechanism_not_supported());
    }
    if has_token && !has_salt && !has_password {
        return Err(SubsonicError::missing_parameter("s"));
    }
    if !has_password && has_salt && !has_token {
        return Err(SubsonicError::missing_parameter("t"));
    }
    let Some(user) = state.app_config.get_user_credentials(username) else {
        state.auth.login_throttle.record_failure_exact(&throttle_user, &throttle_addr);
        warn!("Subsonic sign-in rejected for '{}' from {client_ip}", sanitize_sensitive_info(username));
        return Err(SubsonicError::wrong_credentials());
    };
    let secret = user.subsonic_password.as_deref().unwrap_or(user.password.as_str());
    let valid = if has_password {
        let decoded = decode_password(params.get("p").unwrap_or_default());
        constant_time_eq(&decoded, secret.as_bytes())
    } else {
        let expected = token_hex(secret, params.get("s").unwrap_or_default());
        let provided = params.get("t").unwrap_or_default().to_ascii_lowercase();
        constant_time_eq(expected.as_bytes(), provided.as_bytes())
    };
    if !valid {
        state.auth.login_throttle.record_failure_exact(&throttle_user, &throttle_addr);
        warn!("Subsonic sign-in rejected for '{}' from {client_ip}", sanitize_sensitive_info(username));
        return Err(SubsonicError::wrong_credentials());
    }
    state.auth.login_throttle.record_success_exact(&throttle_user, &throttle_addr);
    authorize(state, user, fingerprint)
}

/// A matched credential still needs an allowed account: the shared
/// permission check (expiry, status, unresolved plan, invalid filter),
/// the music player feature and the per-user network access rules the
/// proxy APIs enforce for the same account.
fn authorize(
    state: &AppState,
    user: Arc<ProxyUserCredentials>,
    fingerprint: &Fingerprint,
) -> Result<SubsonicUser, SubsonicError> {
    if user.permission_denied(&state.app_config) || !user.player_features.music {
        warn!("Subsonic access denied for '{}'", sanitize_sensitive_info(&user.username));
        return Err(SubsonicError::not_authorized());
    }
    let checked = fingerprint.trusted_ip.map_or_else(String::new, |ip| ip.to_string());
    let shown = if checked.is_empty() { "unknown" } else { checked.as_str() };
    let policy = state.app_config.get_geoip_unavailable_policy();
    match evaluate_network_access(&user, &checked, &state.geoip, policy) {
        NetworkAccessDecision::Allowed => {}
        NetworkAccessDecision::AllowedGeoIpUnavailable => {
            log_network_access_allowed_geoip_unavailable(&user.username, shown);
        }
        NetworkAccessDecision::Denied(reason) => {
            log_network_access_denied(&user.username, shown, reason.as_str());
            return Err(SubsonicError::not_authorized());
        }
    }
    let Some((_, target)) = state.app_config.get_target_for_username(&user.username) else {
        warn!("Subsonic access denied, no target for '{}'", sanitize_sensitive_info(&user.username));
        return Err(SubsonicError::not_authorized());
    };
    let Some(key) = user.music_state_key() else {
        error!(
            "Subsonic access denied for '{}': the account has no music id; restart tuliprox or save the \
             account once to assign one, music access stays disabled until then",
            sanitize_sensitive_info(&user.username)
        );
        return Err(SubsonicError::not_authorized());
    };
    if let Some(usernames) = state.subsonic_users.blocked_usernames_for_key(&key) {
        error!(
            "Subsonic access denied for '{}': users {} share the music state key '{key}'",
            sanitize_sensitive_info(&user.username),
            usernames.join(", ")
        );
        return Err(SubsonicError::not_authorized());
    }
    let epoch = state.subsonic_users.epoch(&key);
    Ok(SubsonicUser { username: user.username.clone(), credentials: user, target, key, epoch })
}

/// The hex token for one secret and salt: md5 of secret followed by salt.
pub fn token_hex(secret: &str, salt: &str) -> String {
    let mut hasher = md5::Md5::new();
    hasher.update(secret.as_bytes());
    hasher.update(salt.as_bytes());
    hex::encode(hasher.finalize())
}

/// Decodes an `enc:<hex>` password; anything else stays literal, and an
/// undecodable enc value stays literal too.
fn decode_password(password: &str) -> Vec<u8> {
    if let Some(encoded) = password.strip_prefix("enc:") {
        if let Ok(decoded) = hex::decode(encoded) {
            return decoded;
        }
    }
    password.as_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::{decode_password, token_hex};

    #[test]
    fn token_is_md5_of_secret_then_salt() {
        // Known vector from the Subsonic documentation: password
        // "sesame" with salt "c19b2d" gives this token.
        assert_eq!(token_hex("sesame", "c19b2d"), "26719a1196d2a940705a59634eb18eab");
        assert_eq!(token_hex("sesame", "c19b2d").len(), 32);
        assert_ne!(token_hex("sesame", "c19b2d"), token_hex("c19b2d", "sesame"));
    }

    #[test]
    fn enc_password_decodes_hex() {
        assert_eq!(decode_password("enc:616263"), b"abc".to_vec());
        assert_eq!(decode_password("plain"), b"plain".to_vec());
        assert_eq!(decode_password("enc:zz"), b"enc:zz".to_vec());
        assert_eq!(decode_password("enc:616"), b"enc:616".to_vec());
    }
}
