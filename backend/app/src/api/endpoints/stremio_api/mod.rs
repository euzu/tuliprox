//! Stremio addon API under `/stremio/{token}/{target}`.
//!
//! Routes follow the Stremio addon protocol: a manifest, catalog, meta and
//! stream resources. Authentication lives in the token path segment, so
//! every response is private and never stored.

mod auth;
mod catalog;
mod meta;
mod stream;

#[cfg(test)]
mod tests;

use crate::api::model::AppState;
pub use auth::{authorize_stremio, StremioContext};
use axum::{
    http::{header, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use shared::model::{PlaylistItemType, XtreamCluster};
use std::sync::Arc;

pub(super) const MAX_GROUP_NAME_BYTES: usize = 512;

/// Registers the Stremio addon routes with their open CORS layer.
pub fn stremio_api_register() -> Router<Arc<AppState>> {
    let cors = tower_http::cors::CorsLayer::new()
        .allow_origin(tower_http::cors::Any)
        .allow_methods([Method::GET, Method::HEAD, Method::OPTIONS])
        .allow_headers(tower_http::cors::Any)
        .max_age(std::time::Duration::from_hours(1));
    Router::new()
        .route("/stremio/{token}/{target}/manifest.json", get(catalog::manifest))
        .route("/stremio/{token}/{target}/catalog/{stremio_type}/{id_json}", get(catalog::catalog))
        .route("/stremio/{token}/{target}/catalog/{stremio_type}/{id}/{extra_json}", get(catalog::catalog_with_extra))
        .route("/stremio/{token}/{target}/meta/{stremio_type}/{id_json}", get(meta::meta))
        .route("/stremio/{token}/{target}/stream/{stremio_type}/{id_json}", get(stream::stream))
        .layer(cors)
}

/// Applies the private cache header every Stremio response carries.
pub fn apply_private_headers(response: &mut Response) {
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
}

/// A JSON response with the private cache header.
pub fn json_response(status: StatusCode, value: serde_json::Value) -> Response {
    let mut response = (status, axum::Json(value)).into_response();
    apply_private_headers(&mut response);
    response
}

/// An empty response with the private cache header.
pub fn empty_response(status: StatusCode) -> Response {
    let mut response = status.into_response();
    apply_private_headers(&mut response);
    response
}

/// An empty `200 OK` for `HEAD` requests: JSON content type, no body.
pub fn empty_ok_response() -> Response {
    let mut response = Response::new(axum::body::Body::empty());
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    apply_private_headers(&mut response);
    response
}

/// The addon display name of one target.
pub fn addon_name(ctx: &StremioContext) -> String {
    ctx.stremio.name.clone().unwrap_or_else(|| format!("Tuliprox {}", ctx.target.name))
}

/// The addon description of one target.
pub fn addon_description(ctx: &StremioContext) -> String {
    ctx.stremio.description.clone().unwrap_or_else(|| format!("Tuliprox target {}", ctx.target.name))
}

/// Strips the `.json` suffix a protocol segment must carry.
pub fn strip_json_suffix(segment: &str) -> Option<&str> { segment.strip_suffix(".json") }

/// The three Stremio item types served by this addon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StremioType {
    Tv,
    Movie,
    Series,
}

impl StremioType {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "tv" => Some(Self::Tv),
            "movie" => Some(Self::Movie),
            "series" => Some(Self::Series),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tv => "tv",
            Self::Movie => "movie",
            Self::Series => "series",
        }
    }

    pub const fn cluster(self) -> XtreamCluster {
        match self {
            Self::Tv => XtreamCluster::Live,
            Self::Movie => XtreamCluster::Video,
            Self::Series => XtreamCluster::Series,
        }
    }

    pub const fn resource_cluster(self) -> &'static str {
        match self {
            Self::Tv => "live",
            Self::Movie => "movie",
            Self::Series => "series",
        }
    }

    pub fn accepts(self, item_type: PlaylistItemType) -> bool {
        match self {
            Self::Tv => item_type.is_live(),
            Self::Movie => item_type.is_video(),
            Self::Series => item_type.is_series_info(),
        }
    }
}

/// The manifest id of one target: the plain name when it is already a valid
/// slug, otherwise a slug plus a short hash of the full name.
pub fn addon_id(target_name: &str) -> String {
    if !target_name.is_empty()
        && target_name.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return format!("org.tuliprox.{target_name}");
    }
    let hash = blake3::hash(target_name.as_bytes());
    let bytes = hash.as_bytes();
    let hash8 = format!("{:02x}{:02x}{:02x}{:02x}", bytes[0], bytes[1], bytes[2], bytes[3]);
    let mut slug = String::new();
    for ch in target_name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        format!("org.tuliprox.target-{hash8}")
    } else {
        format!("org.tuliprox.{slug}-{hash8}")
    }
}

/// Encodes a group name into its catalog id.
pub fn encode_catalog_id(kind: StremioType, group_name: &str) -> String {
    format!("tuliprox_{}_{}", kind.as_str(), URL_SAFE_NO_PAD.encode(group_name.as_bytes()))
}

/// Decodes a catalog id for `kind`. Invalid, oversized or blank ids count as unknown.
pub fn decode_catalog_id(kind: StremioType, catalog_id: &str) -> Option<String> {
    let prefix = format!("tuliprox_{}_", kind.as_str());
    let encoded = catalog_id.strip_prefix(&prefix)?;
    // 512 bytes need at most 683 base64 characters without padding.
    if encoded.len() > 683 {
        return None;
    }
    let decoded = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    if decoded.len() > MAX_GROUP_NAME_BYTES {
        return None;
    }
    let group = String::from_utf8(decoded).ok()?;
    (!group.trim().is_empty()).then_some(group)
}

/// One parsed item id: a single item, or one episode of a series.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedItemId {
    pub kind: StremioType,
    pub virtual_id: u32,
    pub episode_id: Option<u32>,
}

/// Formats the item id of one item or episode.
pub fn format_item_id(kind: StremioType, virtual_id: u32, episode_id: Option<u32>) -> String {
    match episode_id {
        Some(episode_id) => format!("tuliprox:{}:{virtual_id}:{episode_id}", kind.as_str()),
        None => format!("tuliprox:{}:{virtual_id}", kind.as_str()),
    }
}

fn parse_non_zero_id(segment: &str) -> Option<u32> { segment.parse::<u32>().ok().filter(|id| *id > 0) }

/// Parses an item id for `expected`. An unknown prefix is `404`, a malformed
/// `tuliprox:` id is `400`.
pub fn parse_item_id(expected: StremioType, item_id: &str) -> Result<ParsedItemId, StatusCode> {
    let Some(rest) = item_id.strip_prefix("tuliprox:") else {
        return Err(StatusCode::NOT_FOUND);
    };
    let mut parts = rest.split(':');
    let (Some(type_name), Some(first), extra) = (parts.next(), parts.next(), parts.next()) else {
        return Err(StatusCode::BAD_REQUEST);
    };
    if parts.next().is_some() || type_name != expected.as_str() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let Some(virtual_id) = parse_non_zero_id(first) else {
        return Err(StatusCode::BAD_REQUEST);
    };
    let episode_id = match extra {
        None => None,
        Some(episode) => {
            if expected != StremioType::Series {
                return Err(StatusCode::BAD_REQUEST);
            }
            let Some(episode_id) = parse_non_zero_id(episode) else {
                return Err(StatusCode::BAD_REQUEST);
            };
            Some(episode_id)
        }
    };
    Ok(ParsedItemId { kind: expected, virtual_id, episode_id })
}
