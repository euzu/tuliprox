//! System endpoints: ping, license, extensions and token info.

use super::{
    response::{SubsonicError, SubsonicResult},
    SubsonicRequest,
};
use serde::Serialize;
use serde_json::Value;

/// `OpenSubsonic` extensions this server offers. Later endpoint groups
/// append their entries here.
pub const OPEN_SUBSONIC_EXTENSIONS: &[(&str, &[u32])] = &[
    ("formPost", &[1]),
    ("apiKeyAuthentication", &[1]),
    ("songLyrics", &[1]),
    ("transcodeOffset", &[1]),
    ("indexBasedQueue", &[1]),
];

const LICENSE_EXPIRES: &str = "9999-12-31T23:59:59Z";

#[derive(Serialize)]
struct EmptyPayload {}

#[derive(Serialize)]
struct LicensePayload {
    #[serde(rename = "license")]
    license_info: License,
}

#[derive(Serialize)]
struct License {
    valid: bool,
    email: String,
    #[serde(rename = "licenseExpires")]
    expires: String,
}

#[derive(Serialize)]
struct ExtensionsPayload {
    #[serde(rename = "openSubsonicExtensions")]
    extensions: Vec<Extension>,
}

#[derive(Serialize)]
struct Extension {
    name: String,
    versions: Vec<u32>,
}

#[derive(Serialize)]
struct TokenInfoPayload {
    #[serde(rename = "tokenInfo")]
    token_info: TokenInfo,
}

#[derive(Serialize)]
struct TokenInfo {
    username: String,
}

pub async fn ping(_req: SubsonicRequest) -> SubsonicResult<Value> {
    serde_json::to_value(EmptyPayload {}).map_err(SubsonicError::from)
}

pub async fn get_license(_req: SubsonicRequest) -> SubsonicResult<Value> {
    let payload = LicensePayload {
        license_info: License { valid: true, email: String::new(), expires: LICENSE_EXPIRES.to_string() },
    };
    serde_json::to_value(payload).map_err(SubsonicError::from)
}

pub async fn get_open_subsonic_extensions(req: SubsonicRequest) -> SubsonicResult<Value> {
    let transcoding_enabled =
        req.state.app_config.config.load().subsonic.as_ref().is_some_and(|config| config.transcoding);
    let payload = ExtensionsPayload {
        extensions: OPEN_SUBSONIC_EXTENSIONS
            .iter()
            .filter(|(name, _)| *name != "transcodeOffset" || transcoding_enabled)
            .map(|(name, versions)| Extension { name: (*name).to_string(), versions: versions.to_vec() })
            .collect(),
    };
    serde_json::to_value(payload).map_err(SubsonicError::from)
}

pub async fn token_info(req: SubsonicRequest) -> SubsonicResult<Value> {
    let Some(user) = &req.user else { return Err(SubsonicError::invalid_api_key()) };
    let payload = TokenInfoPayload { token_info: TokenInfo { username: user.username.clone() } };
    serde_json::to_value(payload).map_err(SubsonicError::from)
}
