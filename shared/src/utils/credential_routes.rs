//! Single source of truth for route patterns carrying credential or token path segments.
//!
//! Server route registrations in `backend/app` reference these pattern constants directly,
//! and [`mask_path_by_routes`] / [`mask_path_with_route_pattern`] derive the masked segments
//! from the `{username}`, `{password}`, `{token}`, `{*token}`, and `{hls_access_lease_id}`
//! placeholders so adding or changing a route cannot leave credentials unmasked in logs.

use std::borrow::Cow;

pub const ROUTE_XTREAM_LIVE_STREAM_ALT: &str = "/{username}/{password}/{stream_id}";
pub const ROUTE_XTREAM_LIVE_STREAM: &str = "/live/{username}/{password}/{stream_id}";
pub const ROUTE_XTREAM_MOVIE_STREAM: &str = "/movie/{username}/{password}/{stream_id}";
pub const ROUTE_XTREAM_SERIES_STREAM: &str = "/series/{username}/{password}/{stream_id}";
pub const ROUTE_XTREAM_TIMESHIFT_STREAM: &str = "/timeshift/{username}/{password}/{duration}/{start}/{stream_id}";
pub const ROUTE_XTREAM_LIVE_RESOURCE: &str = "/resource/live/{username}/{password}/{stream_id}/{resource}";
pub const ROUTE_XTREAM_MOVIE_RESOURCE: &str = "/resource/movie/{username}/{password}/{stream_id}/{resource}";
pub const ROUTE_XTREAM_SERIES_RESOURCE: &str = "/resource/series/{username}/{password}/{stream_id}/{resource}";
pub const ROUTE_XTREAM_TOKEN_STREAM: &str = "/token/{token}/{target_id}/{cluster}/{stream_id}";

pub const ROUTE_M3U_STREAM_ALT: &str = "/m3u-stream/{username}/{password}/{stream_id}";
pub const ROUTE_M3U_STREAM_LIVE: &str = "/m3u-stream/live/{username}/{password}/{stream_id}";
pub const ROUTE_M3U_STREAM_MOVIE: &str = "/m3u-stream/movie/{username}/{password}/{stream_id}";
pub const ROUTE_M3U_STREAM_SERIES: &str = "/m3u-stream/series/{username}/{password}/{stream_id}";
pub const ROUTE_M3U_STREAM_ALT_NESTED: &str = "/m3u-stream/{username}/{password}/{stream_id}/{file}";
pub const ROUTE_M3U_STREAM_LIVE_NESTED: &str = "/m3u-stream/live/{username}/{password}/{stream_id}/{file}";
pub const ROUTE_M3U_RESOURCE: &str = "/resource/m3u/{username}/{password}/{stream_id}/{resource}";
pub const ROUTE_M3U_CATCHUP: &str = "/m3u-catchup/{token}";

pub const ROUTE_EPG_RESOURCE: &str = "/resource/epg/{username}/{password}/{resource}";

pub const ROUTE_HLS_STREAM: &str = "/hls/{username}/{password}/{target_id}/{input_id}/{stream_id}/{*token}";
pub const ROUTE_HLS_SHARED_MANIFEST: &str = "/hls/shared/live/{proxy_session_id}/{hls_access_lease_id}/manifest.m3u8";
pub const ROUTE_HLS_SHARED_TERMINAL: &str =
    "/hls/shared/live/{proxy_session_id}/{hls_access_lease_id}/terminal/{generation}/{terminal_file}";
pub const ROUTE_HLS_SHARED_SEGMENT: &str = "/hls/shared/live/{proxy_session_id}/{hls_access_lease_id}/{segment_file}";
pub const ROUTE_HLS_SHARED_MAP: &str = "/hls/shared/live/{proxy_session_id}/{hls_access_lease_id}/map/{map_file}";
pub const ROUTE_HLS_SHARED_RESOURCE: &str =
    "/hls/shared/live/{proxy_session_id}/{hls_access_lease_id}/r/{resource_file}";

pub const ROUTE_CVS_HLS_PROVISIONING: &str = "/cvs/hls/{username}/{password}/provisioning.m3u8";
pub const ROUTE_CVS_TYPED: &str = "/cvs/{route_kind}/{username}/{password}/{stream_type}";
pub const ROUTE_CVS: &str = "/cvs/{username}/{password}/{stream_type}";

pub const ROUTE_PROVIDER_RESOLVE: &str = "/provider/resolve/{token}";

pub const ROUTE_STREMIO_MANIFEST: &str = "/stremio/{token}/{target}/manifest.json";
pub const ROUTE_STREMIO_CATALOG: &str = "/stremio/{token}/{target}/catalog/{stremio_type}/{id_json}";
pub const ROUTE_STREMIO_CATALOG_EXTRA: &str = "/stremio/{token}/{target}/catalog/{stremio_type}/{id}/{extra_json}";
pub const ROUTE_STREMIO_META: &str = "/stremio/{token}/{target}/meta/{stremio_type}/{id_json}";
pub const ROUTE_STREMIO_STREAM: &str = "/stremio/{token}/{target}/stream/{stremio_type}/{id_json}";

pub const ROUTE_V1_PLAYLIST_WEBPLAYER: &str = "/playlist/webplayer/{token}/{target_id}/{cluster}/{stream_id}";
pub const ROUTE_V1_PLAYLIST_RECORDING: &str = "/playlist/recording/{token}/{cluster}/{virtual_id}";
pub const ROUTE_PLAYER_STREAM: &str = "/api/v1/player/stream/{id}/{file}";

/// Metadata describing a credential-bearing route pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CredentialRouteSpec<'a> {
    pub pattern: &'a str,
    /// Upstream/Xtream prefixes whose historical log format collapses `{username}/{password}` to one `***`.
    pub collapse_user_pass: bool,
    /// Route mounted under `[/{web_ui_path}]/api/v1` (or with `{web_ui_path}` prefix).
    pub allow_api_v1_prefix: bool,
    /// One more placeholder of this route whose value alone grants access, such as a session id.
    pub extra_secret: Option<&'static str>,
}

/// Ordered most-specific-first (more literal segments before parameterized segments).
pub const CREDENTIAL_ROUTES: &[CredentialRouteSpec<'static>] = &[
    // Resource routes (3 literals before user/pass)
    CredentialRouteSpec {
        pattern: ROUTE_XTREAM_LIVE_RESOURCE,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_XTREAM_MOVIE_RESOURCE,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_XTREAM_SERIES_RESOURCE,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_M3U_RESOURCE,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_EPG_RESOURCE,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    // Fallback resource routes before the generic /resource/{username}/{password} rule
    CredentialRouteSpec {
        pattern: "/resource/live/{username}/{password}/{*rest}",
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: "/resource/movie/{username}/{password}/{*rest}",
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: "/resource/series/{username}/{password}/{*rest}",
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: "/resource/m3u/{username}/{password}/{*rest}",
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: "/resource/epg/{username}/{password}/{*rest}",
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    // Generic upstream resource paths
    CredentialRouteSpec {
        pattern: "/resource/{username}/{password}/{*rest}",
        collapse_user_pass: true,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    // HLS shared live routes (3 literals before params)
    CredentialRouteSpec {
        pattern: ROUTE_HLS_SHARED_TERMINAL,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_HLS_SHARED_MANIFEST,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_HLS_SHARED_MAP,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_HLS_SHARED_RESOURCE,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_HLS_SHARED_SEGMENT,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_HLS_STREAM,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    // CVS routes (specific literal routes before parameterized route_kind)
    CredentialRouteSpec {
        pattern: ROUTE_CVS_HLS_PROVISIONING,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_CVS_TYPED,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_CVS,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    // M3U stream routes (2-literal subpaths before 1-literal parameterized paths)
    CredentialRouteSpec {
        pattern: ROUTE_M3U_STREAM_LIVE_NESTED,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_M3U_STREAM_LIVE,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_M3U_STREAM_MOVIE,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_M3U_STREAM_SERIES,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: "/m3u-stream/live/{username}/{password}/{*rest}",
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: "/m3u-stream/movie/{username}/{password}/{*rest}",
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: "/m3u-stream/series/{username}/{password}/{*rest}",
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_M3U_STREAM_ALT_NESTED,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_M3U_STREAM_ALT,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: "/m3u-stream/{username}/{password}/{*rest}",
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    // Token & resolve routes
    CredentialRouteSpec {
        pattern: ROUTE_PROVIDER_RESOLVE,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_M3U_CATCHUP,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_XTREAM_TOKEN_STREAM,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    // Stremio routes
    CredentialRouteSpec {
        pattern: ROUTE_STREMIO_MANIFEST,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_STREMIO_CATALOG_EXTRA,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_STREMIO_CATALOG,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_STREMIO_META,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_STREMIO_STREAM,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    // Web UI /v1 routes
    CredentialRouteSpec {
        pattern: ROUTE_V1_PLAYLIST_WEBPLAYER,
        collapse_user_pass: false,
        allow_api_v1_prefix: true,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_V1_PLAYLIST_RECORDING,
        collapse_user_pass: false,
        allow_api_v1_prefix: true,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: ROUTE_PLAYER_STREAM,
        collapse_user_pass: false,
        allow_api_v1_prefix: true,
        extra_secret: Some("{id}"),
    },
    // Web UI /v1 routes whose path carries a session id, a session token or a sealed URL
    CredentialRouteSpec {
        pattern: "/me/player/sessions/{id}/heartbeat",
        collapse_user_pass: false,
        allow_api_v1_prefix: true,
        extra_secret: Some("{id}"),
    },
    CredentialRouteSpec {
        pattern: "/me/player/sessions/{id}",
        collapse_user_pass: false,
        allow_api_v1_prefix: true,
        extra_secret: Some("{id}"),
    },
    CredentialRouteSpec {
        pattern: "/playlist/player/sessions/{id}/heartbeat",
        collapse_user_pass: false,
        allow_api_v1_prefix: true,
        extra_secret: Some("{id}"),
    },
    CredentialRouteSpec {
        pattern: "/playlist/player/sessions/{id}",
        collapse_user_pass: false,
        allow_api_v1_prefix: true,
        extra_secret: Some("{id}"),
    },
    CredentialRouteSpec {
        pattern: "/playlist/resource/{resource}",
        collapse_user_pass: false,
        allow_api_v1_prefix: true,
        extra_secret: Some("{resource}"),
    },
    CredentialRouteSpec {
        pattern: "/user/{username}/session/{session_token}",
        collapse_user_pass: false,
        allow_api_v1_prefix: true,
        extra_secret: None,
    },
    // Xtream & upstream provider stream prefixes (historical collapsed format)
    CredentialRouteSpec {
        pattern: "/live/{username}/{password}/{*rest}",
        collapse_user_pass: true,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: "/video/{username}/{password}/{*rest}",
        collapse_user_pass: true,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: "/movie/{username}/{password}/{*rest}",
        collapse_user_pass: true,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: "/series/{username}/{password}/{*rest}",
        collapse_user_pass: true,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: "/timeshift/{username}/{password}/{*rest}",
        collapse_user_pass: true,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: "/streaming/{username}/{password}/{*rest}",
        collapse_user_pass: true,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: "/xtream/{username}/{password}/{*rest}",
        collapse_user_pass: true,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
    CredentialRouteSpec {
        pattern: "/timeshift.php/{username}/{password}/{*rest}",
        collapse_user_pass: true,
        allow_api_v1_prefix: false,
        extra_secret: None,
    },
];

const RESERVED_FIRST_SEGMENTS: &[&str] = &[
    "api",
    "static",
    "assets",
    "plugins",
    "ws",
    ".well-known",
    "healthcheck",
    "ready",
    "hls",
    "stremio",
    "cvs",
    "resource",
    "m3u-stream",
    "m3u-catchup",
    "provider",
    "token",
    "rest",
    "live",
    "video",
    "movie",
    "series",
    "timeshift",
    "streaming",
    "xtream",
    "timeshift.php",
    "player_api.php",
    "panel_api.php",
    "get.php",
    "apiget",
    "m3u",
    "xmltv.php",
    "epg",
    "update",
    "device.xml",
    "device.json",
    "discover.json",
    "lineup_status.json",
    "lineup.json",
    "lineup.post",
    "auto",
];

fn is_secret_placeholder(seg: &str, extra_secret: Option<&str>) -> bool {
    matches!(seg, "{username}" | "{password}" | "{token}" | "{*token}" | "{hls_access_lease_id}" | "{session_token}")
        || extra_secret == Some(seg)
}

/// Splits off the empty segments a trailing slash leaves behind.
fn split_trailing_empty<'s, 'p>(segments: &'s [&'p str]) -> (&'s [&'p str], &'s [&'p str]) {
    segments.split_at(segments.iter().rposition(|segment| !segment.is_empty()).map_or(0, |last| last + 1))
}

fn is_xtream_stream_id(seg: &str) -> bool {
    let digits_part = seg.split_once('.').map_or(seg, |(head, ext)| {
        if !ext.is_empty() && ext.len() <= 8 && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
            head
        } else {
            ""
        }
    });
    !digits_part.is_empty() && digits_part.bytes().all(|b| b.is_ascii_digit())
}

fn apply_spec_to_segments(segments: &[&str], spec: &CredentialRouteSpec<'_>) -> Option<String> {
    let pattern_segs: Vec<&str> = spec.pattern.trim_start_matches('/').split('/').collect();
    if pattern_segs.is_empty() {
        return None;
    }
    // A trailing slash must not stop the segments in front of it from being masked.
    let (segments, trailing) = split_trailing_empty(segments);

    let (prefix_len, matched_segs) = if spec.allow_api_v1_prefix {
        let api_pos =
            segments.windows(2).position(|w| w[0].eq_ignore_ascii_case("api") && w[1].eq_ignore_ascii_case("v1"))?;
        if spec.pattern.starts_with("/api/v1/") {
            (api_pos, &segments[api_pos..])
        } else {
            (api_pos + 2, &segments[api_pos + 2..])
        }
    } else {
        (0, segments)
    };

    let tail_wildcard = pattern_segs.last().and_then(|s| s.strip_prefix("{*")).and_then(|s| s.strip_suffix('}'));
    if let Some(wild) = tail_wildcard {
        // `{*rest}` may match zero trailing segments so truncated URLs still hit specific fallbacks.
        let allows_empty_tail = wild == "rest" || !trailing.is_empty();
        if matched_segs.len() + usize::from(allows_empty_tail) < pattern_segs.len() {
            return None;
        }
    } else if matched_segs.len() != pattern_segs.len() {
        return None;
    }

    let mut out_segs: Vec<&str> = Vec::with_capacity(segments.len());
    out_segs.extend_from_slice(&segments[..prefix_len]);

    let mut idx = 0;
    while idx < pattern_segs.len() {
        let pseg = pattern_segs[idx];
        if let Some(wild) = pseg.strip_prefix("{*").and_then(|s| s.strip_suffix('}')) {
            let tail = &matched_segs[idx..];
            if wild == "token" && !tail.is_empty() {
                out_segs.push("***");
            } else {
                out_segs.extend_from_slice(tail);
            }
            break;
        }
        let sseg = matched_segs[idx];

        if pseg.starts_with('{') && pseg.ends_with('}') {
            if sseg.is_empty() {
                return None;
            }
            if spec.collapse_user_pass && pseg == "{username}" {
                if sseg == "***" {
                    return None;
                }
                if pattern_segs.get(idx + 1) == Some(&"{password}") && !matched_segs[idx + 1].is_empty() {
                    out_segs.push("***");
                    idx += 2;
                    continue;
                }
            }
            if is_secret_placeholder(pseg, spec.extra_secret) {
                out_segs.push("***");
            } else {
                out_segs.push(sseg);
            }
        } else if sseg.eq_ignore_ascii_case(pseg) {
            out_segs.push(sseg);
        } else {
            return None;
        }
        idx += 1;
    }

    out_segs.extend_from_slice(trailing);
    Some(format!("/{}", out_segs.join("/")))
}

/// Masks a request path using the registered credential route table.
/// Returns `Cow::Borrowed(path)` when no credential route matches.
#[must_use]
pub fn mask_path_by_routes(path: &str) -> Cow<'_, str> {
    if !path.starts_with('/') {
        return Cow::Borrowed(path);
    }
    let segments: Vec<&str> = path[1..].split('/').collect();
    for spec in CREDENTIAL_ROUTES {
        if let Some(masked) = apply_spec_to_segments(&segments, spec) {
            return Cow::Owned(masked);
        }
    }
    // Root Xtream alt live stream: /{username}/{password}/{stream_id}
    let (segments, trailing) = split_trailing_empty(&segments);
    if segments.len() == 3
        && !segments[0].is_empty()
        && !segments[1].is_empty()
        && !RESERVED_FIRST_SEGMENTS.iter().any(|r| segments[0].eq_ignore_ascii_case(r))
        && is_xtream_stream_id(segments[2])
    {
        return Cow::Owned(format!("/***/***/{}{}", segments[2], "/".repeat(trailing.len())));
    }
    Cow::Borrowed(path)
}

/// The extra secret placeholder of a matched route template, which may carry a path prefix.
fn extra_secret_of(pattern: &str) -> Option<&'static str> {
    CREDENTIAL_ROUTES
        .iter()
        .filter_map(|spec| Some((spec.pattern, spec.extra_secret?)))
        .find_map(|(route, secret)| pattern.ends_with(route).then_some(secret))
}

/// Masks a concrete request `path` using the exact Axum `MatchedPath` template.
/// Used by server request logging so even non-numeric `stream_id` values on
/// `/{username}/{password}/{stream_id}` or any future route with `{username}`,
/// `{password}`, `{token}`, or `{hls_access_lease_id}` are masked automatically.
#[must_use]
pub fn mask_path_with_route_pattern<'a>(path: &'a str, pattern: &str) -> Cow<'a, str> {
    if !path.starts_with('/') || !pattern.starts_with('/') {
        return Cow::Borrowed(path);
    }
    let spec = CredentialRouteSpec {
        pattern,
        collapse_user_pass: false,
        allow_api_v1_prefix: false,
        extra_secret: extra_secret_of(pattern),
    };
    let segments: Vec<&str> = path[1..].split('/').collect();
    // Exact pattern match first; if the route was nested under a web_ui_path prefix, try matching the suffix.
    if let Some(masked) = apply_spec_to_segments(&segments, &spec) {
        return Cow::Owned(masked);
    }
    Cow::Borrowed(path)
}
