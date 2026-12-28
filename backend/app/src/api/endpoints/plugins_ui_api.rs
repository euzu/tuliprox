//! `GET /api/v1/plugins/ui`, the plugin UI frame files under
//! `/plugins/{id}/ui/{*path}` with the frame CSP, and the host-provided
//! `/plugins/{id}/ui/_sdk/bridge.js`, `_sdk/ui.js`, `_sdk/ui.css` and
//! `_sdk/montserrat-regular.woff`.
//!
//! The frame routes cannot require auth: an iframe `src` carries no token. They
//! are safe because a plugin document runs in an opaque origin (the CSP carries
//! `sandbox allow-scripts`), so everything here fails closed. An unknown id, a
//! plugin that is not `enabled`, an unsafe path, a file type off the allowlist
//! and every I/O problem are a plain `404`. Only the frame routes carry the
//! frame headers; the list is an ordinary JSON route under `SystemRead`.
//!
//! The frame routes are built by [`plugins_ui_frames_register`], which mounts
//! under `web_ui_path` like the other static routes. A build without the
//! `plugins` feature has no frame routes and an empty list.

use crate::api::{auth_middleware::permission_layer, model::AppState};
#[cfg(feature = "plugins")]
use axum::{
    body::Body,
    extract::{rejection::PathRejection, Path, State},
    http::{header, HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use axum::{routing::get, Json, Router};
use shared::model::{Permission, PluginUiDto};
#[cfg(feature = "plugins")]
use shared::utils::concat_path_leading_slash;
use std::sync::Arc;
#[cfg(feature = "plugins")]
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    sync::OnceLock,
};
#[cfg(feature = "plugins")]
use tuliprox_plugins::PluginSystem;

/// The frame-side client of the bridge protocol.
#[cfg(feature = "plugins")]
const BRIDGE_JS: &str = include_str!("plugin_bridge.js");

/// The plugin UI kit styles. Compiled from `frontend/scss/plugin_ui.scss`;
/// the CSS comparison test keeps the committed file in sync.
#[cfg(feature = "plugins")]
const UI_CSS: &str = include_str!("plugin_ui.css");

/// The plugin UI kit script: custom elements for frame pages.
#[cfg(feature = "plugins")]
const UI_JS: &str = include_str!("plugin_ui.js");

/// The font file of the web UI, below the web root.
#[cfg(feature = "plugins")]
const FONT_RELATIVE_PATH: &str = "assets/fonts/montserrat-regular.woff";

fn routes() -> Router<Arc<AppState>> { Router::new().route("/plugins/ui", get(get_plugins_ui)) }

pub fn plugins_ui_api_register_with_permissions(app_state: &Arc<AppState>) -> Router<Arc<AppState>> {
    routes().layer(permission_layer!(app_state, Permission::SystemRead))
}

pub fn plugins_ui_api_register_unprotected() -> Router<Arc<AppState>> { routes() }

/// The unauthenticated frame routes, `/plugins/{id}/ui/{*path}` and the host
/// assets at `/plugins/{id}/ui/_sdk/`, under `web_ui_path`. Frame pages
/// include them as `_sdk/bridge.js` and so on, which resolves from any
/// `web_ui_path`.
#[cfg(feature = "plugins")]
pub fn plugins_ui_frames_register(web_ui_path: &str) -> Router<Arc<AppState>> {
    Router::new()
        .route(&concat_path_leading_slash(web_ui_path, "plugins/{id}/ui/_sdk/bridge.js"), get(get_bridge))
        .route(&concat_path_leading_slash(web_ui_path, "plugins/{id}/ui/_sdk/ui.css"), get(get_ui_css))
        .route(&concat_path_leading_slash(web_ui_path, "plugins/{id}/ui/_sdk/ui.js"), get(get_ui_js))
        .route(&concat_path_leading_slash(web_ui_path, "plugins/{id}/ui/_sdk/montserrat-regular.woff"), get(get_font))
        .route(&concat_path_leading_slash(web_ui_path, "plugins/{id}/ui/{*path}"), get(get_frame_file))
}

#[cfg(not(feature = "plugins"))]
pub fn plugins_ui_frames_register(_web_ui_path: &str) -> Router<Arc<AppState>> { Router::new() }

#[cfg(feature = "plugins")]
async fn get_plugins_ui(State(app_state): State<Arc<AppState>>) -> Json<Vec<PluginUiDto>> {
    let Some(plugins) = app_state.plugins.clone() else {
        return Json(Vec::new());
    };
    // Reads the package's tab schema files.
    Json(tokio::task::spawn_blocking(move || plugins.api_ui()).await.unwrap_or_default())
}

#[cfg(not(feature = "plugins"))]
async fn get_plugins_ui() -> Json<Vec<PluginUiDto>> { Json(Vec::new()) }

#[cfg(feature = "plugins")]
fn not_found() -> Response { StatusCode::NOT_FOUND.into_response() }

/// Whether `If-None-Match` names `etag`: a list, `*`, or a weak validator.
#[cfg(feature = "plugins")]
fn not_modified(headers: &HeaderMap, etag: &str) -> bool {
    headers.get(header::IF_NONE_MATCH).and_then(|value| value.to_str().ok()).is_some_and(|value| {
        value
            .split(',')
            .map(str::trim)
            .any(|candidate| candidate == "*" || candidate == etag || candidate.strip_prefix("W/") == Some(etag))
    })
}

/// A `200` or `304` carrying the six frame headers; `body` is `None` for `304`.
#[cfg(feature = "plugins")]
fn frame_response(status: StatusCode, etag: &str, content_type: &str, length: Option<u64>, body: Body) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    let headers = response.headers_mut();
    for (name, value) in PluginSystem::frame_headers(etag) {
        headers.insert(name, value);
    }
    if status != StatusCode::NOT_MODIFIED {
        if let Ok(value) = header::HeaderValue::from_str(content_type) {
            headers.insert(header::CONTENT_TYPE, value);
        }
    }
    // Web fonts inside an opaque-origin sandbox (`sandbox allow-scripts`) are fetched in CORS mode. The
    // browser checks the header of a `304` too.
    if content_type.starts_with("font/") {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, header::HeaderValue::from_static("*"));
    }
    if let Some(length) = length {
        headers.insert(header::CONTENT_LENGTH, header::HeaderValue::from(length));
    }
    response
}

/// The `ETag` of a compiled-in asset: the crate version, a hash and the
/// length of the body.
#[cfg(feature = "plugins")]
fn embedded_etag(prefix: &str, body: &str) -> String {
    let mut hasher = DefaultHasher::new();
    body.hash(&mut hasher);
    format!("\"{prefix}-{}-{:016x}-{}\"", env!("CARGO_PKG_VERSION"), hasher.finish(), body.len())
}

#[cfg(feature = "plugins")]
fn bridge_etag() -> &'static str {
    static ETAG: OnceLock<String> = OnceLock::new();
    ETAG.get_or_init(|| embedded_etag("bridge", BRIDGE_JS))
}

#[cfg(feature = "plugins")]
fn ui_css_etag() -> &'static str {
    static ETAG: OnceLock<String> = OnceLock::new();
    ETAG.get_or_init(|| embedded_etag("ui-css", UI_CSS))
}

#[cfg(feature = "plugins")]
fn ui_js_etag() -> &'static str {
    static ETAG: OnceLock<String> = OnceLock::new();
    ETAG.get_or_init(|| embedded_etag("ui-js", UI_JS))
}

/// A compiled-in `_sdk` asset as `200`, or `304` when the validator matches.
#[cfg(feature = "plugins")]
fn embedded_response(headers: &HeaderMap, etag: &str, content_type: &str, body: &'static str) -> Response {
    if not_modified(headers, etag) {
        return frame_response(StatusCode::NOT_MODIFIED, etag, content_type, None, Body::empty());
    }
    frame_response(StatusCode::OK, etag, content_type, Some(body.len() as u64), Body::from(body))
}

#[cfg(feature = "plugins")]
async fn get_bridge(headers: HeaderMap) -> Response {
    embedded_response(&headers, bridge_etag(), "text/javascript; charset=utf-8", BRIDGE_JS)
}

#[cfg(feature = "plugins")]
async fn get_ui_css(headers: HeaderMap) -> Response {
    embedded_response(&headers, ui_css_etag(), "text/css; charset=utf-8", UI_CSS)
}

#[cfg(feature = "plugins")]
async fn get_ui_js(headers: HeaderMap) -> Response {
    embedded_response(&headers, ui_js_etag(), "text/javascript; charset=utf-8", UI_JS)
}

/// The web root the font is read from: `api.web_root`, or the default path
/// when it is not set, as in `get_web_dir_path`.
#[cfg(feature = "plugins")]
fn web_root_path(app_state: &Arc<AppState>) -> std::path::PathBuf {
    let web_root = app_state.app_config.config.load().api.web_root.clone();
    if web_root.is_empty() {
        tuliprox_core::utils::get_default_web_root_path()
    } else {
        std::path::PathBuf::from(web_root)
    }
}

/// The web UI font for frame pages. A missing file is a plain `404`; the
/// page then uses its fallback font.
#[cfg(feature = "plugins")]
async fn get_font(State(app_state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let path = web_root_path(&app_state).join(FONT_RELATIVE_PATH);
    let Ok(file) = tokio::fs::File::open(&path).await else {
        return not_found();
    };
    let Ok(meta) = file.metadata().await else {
        return not_found();
    };
    if !meta.is_file() {
        return not_found();
    }
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |elapsed| elapsed.as_millis());
    let etag = format!("\"font-{modified}-{}\"", meta.len());
    if not_modified(&headers, &etag) {
        return frame_response(StatusCode::NOT_MODIFIED, &etag, "font/woff", None, Body::empty());
    }
    let body = Body::from_stream(tokio_util::io::ReaderStream::new(file));
    frame_response(StatusCode::OK, &etag, "font/woff", Some(meta.len()), body)
}

#[cfg(feature = "plugins")]
async fn get_frame_file(
    State(app_state): State<Arc<AppState>>,
    path: Result<Path<(String, String)>, PathRejection>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let Ok(Path((id, file))) = path else {
        return not_found();
    };
    // The capture is decoded once; `%2f` and `%5c` would now look like
    // separators, so the raw path is checked as it arrived.
    if !PluginSystem::ui_path_is_safe(uri.path()) {
        return not_found();
    }
    let Some(plugins) = app_state.plugins.clone() else {
        return not_found();
    };
    let asset = tokio::task::spawn_blocking(move || plugins.ui_asset(&id, &file)).await.ok().flatten();
    let Some(asset) = asset else {
        return not_found();
    };
    // The metadata of the handle that is served, not of the path that was checked.
    let Ok(file) = tokio::fs::File::open(&asset.path).await else {
        return not_found();
    };
    let Ok(meta) = file.metadata().await else {
        return not_found();
    };
    if !meta.is_file() || meta.len() > PluginSystem::MAX_UI_ASSET_BYTES {
        return not_found();
    }
    let etag = asset.etag(&meta);
    if not_modified(&headers, &etag) {
        return frame_response(StatusCode::NOT_MODIFIED, &etag, asset.mime, None, Body::empty());
    }
    let body = Body::from_stream(tokio_util::io::ReaderStream::new(file));
    frame_response(StatusCode::OK, &etag, asset.mime, Some(meta.len()), body)
}

#[cfg(all(test, feature = "plugins"))]
mod tests {
    use super::*;
    use crate::{api::model::create_test_app_state, model::Config};
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tempfile::TempDir;
    use tower::ServiceExt;

    const HEADERS: [&str; 6] = [
        "content-security-policy",
        "x-content-type-options",
        "referrer-policy",
        "cross-origin-resource-policy",
        "cache-control",
        "etag",
    ];

    fn router(dir: &TempDir, web_ui_path: &str) -> Router {
        let config = Config { storage_dir: dir.path().to_string_lossy().to_string(), ..Config::default() };
        plugins_ui_frames_register(web_ui_path).with_state(create_test_app_state(config))
    }

    async fn get_with(router: &Router, uri: &str, extra: &[(&str, &str)]) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut request = Request::builder().method("GET").uri(uri);
        for (name, value) in extra {
            request = request.header(*name, *value);
        }
        let response = router.clone().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
        let (status, headers) = (response.status(), response.headers().clone());
        (status, headers, response.into_body().collect().await.unwrap().to_bytes().to_vec())
    }

    fn assert_frame_headers(headers: &HeaderMap) {
        for name in HEADERS {
            assert!(headers.contains_key(name), "missing {name}");
        }
        let csp = headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
        assert_eq!(csp, PluginSystem::FRAME_CSP);
        assert!(csp.ends_with("sandbox allow-scripts"));
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert_eq!(headers["referrer-policy"], "no-referrer");
        assert_eq!(headers["cross-origin-resource-policy"], "cross-origin");
        assert_eq!(headers["cache-control"], "no-cache");
    }

    #[tokio::test]
    async fn bridge_js_is_served_with_the_script_and_all_six_headers() {
        let dir = TempDir::new().unwrap();
        let (status, headers, body) = get_with(&router(&dir, ""), "/plugins/demo/ui/_sdk/bridge.js", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_frame_headers(&headers);
        assert_eq!(headers[header::CONTENT_TYPE], "text/javascript; charset=utf-8");
        assert_eq!(body, BRIDGE_JS.as_bytes());
    }

    #[tokio::test]
    async fn bridge_js_revalidates_with_a_304_that_keeps_the_headers() {
        let dir = TempDir::new().unwrap();
        let router = router(&dir, "");
        let (_, headers, _) = get_with(&router, "/plugins/demo/ui/_sdk/bridge.js", &[]).await;
        let etag = headers[header::ETAG].to_str().unwrap().to_string();
        for validator in [etag.clone(), format!("W/{etag}"), format!("\"other\", {etag}"), "*".to_string()] {
            let (status, headers, body) =
                get_with(&router, "/plugins/demo/ui/_sdk/bridge.js", &[("if-none-match", validator.as_str())]).await;
            assert_eq!(status, StatusCode::NOT_MODIFIED, "{validator}");
            assert_frame_headers(&headers);
            assert_eq!(body, Vec::<u8>::new());
        }
        let (status, _, _) =
            get_with(&router, "/plugins/demo/ui/_sdk/bridge.js", &[("if-none-match", "\"stale\"")]).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_bridge_is_mounted_under_the_web_ui_path() {
        let dir = TempDir::new().unwrap();
        let router = router(&dir, "ui-base");
        let (status, headers, _) = get_with(&router, "/ui-base/plugins/demo/ui/_sdk/bridge.js", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_frame_headers(&headers);
        let (status, _, _) = get_with(&router, "/plugins/demo/ui/_sdk/bridge.js", &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "not also at the root");
        let (status, _, _) = get_with(&router, "/plugins/_sdk/bridge.js", &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "the old absolute path is gone");
        let (status, _, _) = get_with(&router, "/ui-base/plugins/_sdk/bridge.js", &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "the old absolute path is gone");
    }

    #[tokio::test]
    async fn the_relative_bridge_include_resolves_under_a_non_root_web_ui_path() {
        let dir = TempDir::new().unwrap();
        let router = router(&dir, "ui-base");
        // `<script src="_sdk/bridge.js">` in `/ui-base/plugins/demo/ui/menu.html`.
        let (status, headers, body) = get_with(&router, "/ui-base/plugins/demo/ui/_sdk/bridge.js", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_frame_headers(&headers);
        assert_eq!(body, BRIDGE_JS.as_bytes());
    }

    #[tokio::test]
    async fn with_plugins_off_every_frame_path_is_a_plain_404() {
        let dir = TempDir::new().unwrap();
        let router = router(&dir, "");
        for uri in [
            "/plugins/demo/ui/index.html",
            "/plugins/demo/ui/a/b.js",
            "/plugins/demo/ui/../manifest.yml",
            "/plugins/demo/ui/%2e%2e/manifest.yml",
            "/plugins/demo/ui/a%2fb.js",
            "/plugins/demo/ui/a%5cb.js",
            "/plugins/demo/ui/%00.js",
            "/plugins/demo/ui/%ff.js",
            "/plugins/_sdk/ui/index.html",
        ] {
            let (status, headers, body) = get_with(&router, uri, &[]).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
            assert_eq!(body, Vec::<u8>::new(), "{uri}");
            assert!(!headers.contains_key(header::CONTENT_SECURITY_POLICY), "a 404 is plain: {uri}");
        }
    }

    #[test]
    fn if_none_match_accepts_lists_wildcards_and_weak_validators() {
        let headers = |value: &str| {
            let mut map = HeaderMap::new();
            map.insert(header::IF_NONE_MATCH, value.parse().unwrap());
            map
        };
        assert!(not_modified(&headers("\"a\""), "\"a\""));
        assert!(not_modified(&headers("W/\"a\""), "\"a\""));
        assert!(not_modified(&headers("\"b\" , \"a\""), "\"a\""));
        assert!(not_modified(&headers("*"), "\"a\""));
        assert!(!not_modified(&headers("\"b\""), "\"a\""));
        assert!(!not_modified(&HeaderMap::new(), "\"a\""));
    }

    #[test]
    fn font_frame_responses_allow_opaque_origin_cors() {
        let font = frame_response(StatusCode::OK, "\"e\"", "font/woff", Some(4), Body::empty());
        assert_eq!(font.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).and_then(|v| v.to_str().ok()), Some("*"));

        let revalidated = frame_response(StatusCode::NOT_MODIFIED, "\"e\"", "font/woff2", None, Body::empty());
        assert_eq!(revalidated.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert!(!revalidated.headers().contains_key(header::CONTENT_TYPE));
        let html = frame_response(StatusCode::OK, "\"e\"", "text/html; charset=utf-8", Some(4), Body::empty());
        assert!(!html.headers().contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
    }

    fn router_with_web_root(dir: &TempDir, web_ui_path: &str, web_root: &std::path::Path) -> Router {
        let mut config = Config { storage_dir: dir.path().to_string_lossy().to_string(), ..Config::default() };
        config.api.web_root = web_root.to_string_lossy().to_string();
        plugins_ui_frames_register(web_ui_path).with_state(create_test_app_state(config))
    }

    fn repo_path(relative: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..").join(relative)
    }

    #[tokio::test]
    async fn ui_css_and_ui_js_are_served_like_the_bridge() {
        let dir = TempDir::new().unwrap();
        let router = router(&dir, "");
        for (uri, content_type, body) in [
            ("/plugins/demo/ui/_sdk/ui.css", "text/css; charset=utf-8", UI_CSS.as_bytes()),
            ("/plugins/demo/ui/_sdk/ui.js", "text/javascript; charset=utf-8", UI_JS.as_bytes()),
        ] {
            let (status, headers, served) = get_with(&router, uri, &[]).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert_frame_headers(&headers);
            assert_eq!(headers[header::CONTENT_TYPE], content_type, "{uri}");
            assert_eq!(served, body, "{uri}");
            let etag = headers[header::ETAG].to_str().unwrap().to_string();
            assert!(etag.starts_with('"'), "{uri}: {etag}");
            for validator in [etag.clone(), format!("W/{etag}"), "*".to_string()] {
                let (status, revalidated, body) =
                    get_with(&router, uri, &[("if-none-match", validator.as_str())]).await;
                assert_eq!(status, StatusCode::NOT_MODIFIED, "{uri} {validator}");
                assert_frame_headers(&revalidated);
                assert_eq!(body, Vec::<u8>::new(), "{uri} {validator}");
            }
            let (status, _, _) = get_with(&router, uri, &[("if-none-match", "\"stale\"")]).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
        }
    }

    #[tokio::test]
    async fn ui_assets_are_mounted_under_the_web_ui_path_only() {
        let dir = TempDir::new().unwrap();
        let web = dir.path().join("web");
        std::fs::create_dir_all(web.join("assets/fonts")).unwrap();
        std::fs::write(web.join("assets/fonts/montserrat-regular.woff"), b"wOFF-fake").unwrap();
        let router = router_with_web_root(&dir, "ui-base", &web);
        for name in ["ui.css", "ui.js", "montserrat-regular.woff"] {
            let mounted = format!("/ui-base/plugins/demo/ui/_sdk/{name}");
            let (status, _, _) = get_with(&router, &mounted, &[]).await;
            assert_eq!(status, StatusCode::OK, "{mounted}");
            let at_root = format!("/plugins/demo/ui/_sdk/{name}");
            let (status, _, _) = get_with(&router, &at_root, &[]).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{at_root} is not also at the root");
        }
    }

    #[tokio::test]
    async fn the_font_is_served_from_the_web_root_with_cors() {
        let dir = TempDir::new().unwrap();
        let web = dir.path().join("web");
        let font_dir = web.join("assets/fonts");
        std::fs::create_dir_all(&font_dir).unwrap();
        std::fs::write(font_dir.join("montserrat-regular.woff"), b"wOFF-fake-font").unwrap();
        let router = router_with_web_root(&dir, "", &web);
        let (status, headers, body) = get_with(&router, "/plugins/demo/ui/_sdk/montserrat-regular.woff", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_frame_headers(&headers);
        assert_eq!(headers[header::CONTENT_TYPE], "font/woff");
        assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert_eq!(body, b"wOFF-fake-font");
        let etag = headers[header::ETAG].to_str().unwrap().to_string();
        let (status, revalidated, body) =
            get_with(&router, "/plugins/demo/ui/_sdk/montserrat-regular.woff", &[("if-none-match", etag.as_str())])
                .await;
        assert_eq!(status, StatusCode::NOT_MODIFIED);
        assert_eq!(revalidated[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert_frame_headers(&revalidated);
        assert_eq!(body, Vec::<u8>::new());
    }

    #[tokio::test]
    async fn a_missing_font_is_a_plain_404() {
        let dir = TempDir::new().unwrap();
        let web = dir.path().join("web");
        std::fs::create_dir_all(&web).unwrap();
        let router = router_with_web_root(&dir, "", &web);
        let (status, headers, body) = get_with(&router, "/plugins/demo/ui/_sdk/montserrat-regular.woff", &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body, Vec::<u8>::new());
        assert!(!headers.contains_key(header::CONTENT_SECURITY_POLICY), "a 404 is plain");
    }

    fn scan_used_vars(css: &str) -> std::collections::BTreeSet<String> {
        let mut used = std::collections::BTreeSet::new();
        let mut rest = css;
        while let Some(at) = rest.find("var(--") {
            let tail = &rest[at + 4..];
            let end = tail.find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_')).unwrap_or(tail.len());
            used.insert(tail[..end].to_string());
            rest = &rest[at + 4 + end..];
        }
        used
    }

    fn scan_defined_vars(css: &str) -> std::collections::BTreeSet<String> {
        let mut defined = std::collections::BTreeSet::new();
        let bytes = css.as_bytes();
        let mut i = 0;
        while i + 1 < bytes.len() {
            if bytes[i] == b'-' && bytes[i + 1] == b'-' {
                let start = i + 2;
                let mut end = start;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'-' || bytes[end] == b'_')
                {
                    end += 1;
                }
                let mut colon = end;
                while colon < bytes.len() && bytes[colon] == b' ' {
                    colon += 1;
                }
                if end > start && colon < bytes.len() && bytes[colon] == b':' {
                    defined.insert(css[start - 2..end].to_string());
                }
                i = end.max(i + 2);
            } else {
                i += 1;
            }
        }
        defined
    }

    fn scan_theme_tokens() -> std::collections::BTreeSet<String> {
        let source = std::fs::read_to_string(repo_path("frontend/src/app/components/plugins/plugin_frame.rs")).unwrap();
        let start = source.find("THEME_TOKENS").unwrap();
        let block = &source[start..source[start..].find("];").unwrap() + start];
        let mut tokens = std::collections::BTreeSet::new();
        let mut rest = block;
        while let Some(at) = rest.find('"') {
            let tail = &rest[at + 1..];
            let end = tail.find('"').unwrap();
            let value = &tail[..end];
            if value.starts_with("--") {
                tokens.insert(value.to_string());
            }
            rest = &tail[end + 1..];
        }
        tokens
    }

    #[test]
    fn plugin_ui_css_matches_the_compiled_scss() {
        let compiled = grass::from_path(repo_path("frontend/scss/plugin_ui.scss"), &grass::Options::default()).unwrap();
        if std::env::var("UPDATE_PLUGIN_UI_CSS").is_ok_and(|value| value == "1") {
            std::fs::write(repo_path("backend/app/src/api/endpoints/plugin_ui.css"), &compiled).unwrap();
            return;
        }
        assert!(
            compiled == UI_CSS,
            "plugin_ui.css differs from plugin_ui.scss ({} bytes compiled, {} committed); \
             run UPDATE_PLUGIN_UI_CSS=1 cargo test -p tuliprox --bin tuliprox -- plugin_ui_css",
            compiled.len(),
            UI_CSS.len()
        );
    }

    /// The kit narrows these rules with SCSS variables; the web UI needs them for all its elements.
    #[test]
    fn the_web_ui_keeps_its_plain_element_rules() {
        let options = grass::Options::default().load_path(repo_path("frontend/scss"));
        let css = grass::from_string("@use \"default\"; @use \"app/components/input\";", &options).unwrap();
        for selector in ["textarea, input", "h1", "ul", "li", "select", ":not(input[type=text])"] {
            let rule = format!("\n{selector} {{\n");
            assert!(css.contains(&rule), "the web UI has no rule for {selector}");
            assert!(!UI_CSS.contains(&rule), "the kit changes every {selector} of a page");
        }
    }

    #[test]
    fn plugin_ui_css_uses_only_theme_tokens_and_own_variables() {
        let used = scan_used_vars(UI_CSS);
        let defined = scan_defined_vars(UI_CSS);
        let tokens = scan_theme_tokens();
        assert!(used.contains("--theme-brand-text"), "the variable scan found no theme use");
        assert!(tokens.contains("--theme-brand-text"), "the token scan found no brand text token");
        let allowed: std::collections::BTreeSet<String> = defined.union(&tokens).cloned().collect();
        let offenders: Vec<&String> = used.difference(&allowed).collect();
        assert_eq!(offenders, Vec::<&String>::new(), "variables neither in THEME_TOKENS nor defined by ui.css");
    }

    #[test]
    fn every_class_the_ui_script_uses_exists_in_the_stylesheet() {
        let mut used = std::collections::BTreeSet::new();
        let mut rest = UI_JS;
        while let Some(at) = rest.find("tp__") {
            let tail = &rest[at..];
            let end = tail.find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_')).unwrap();
            used.insert(tail[..end].to_string());
            rest = &tail[end..];
        }
        assert!(used.contains("tp__text-button"), "the class scan found no button class");
        assert!(UI_JS.contains("svg-icon") && UI_CSS.contains(".svg-icon"), "the icon class is styled");
        for class in &used {
            assert!(UI_CSS.contains(&format!(".{class}")), "{class} is used by ui.js but not styled by ui.css");
        }
    }

    #[test]
    fn the_ui_script_has_no_html_injection_sinks() {
        for needle in ["innerHTML", "outerHTML", "insertAdjacentHTML", "document.write", "eval("] {
            assert!(!UI_JS.contains(needle), "ui.js contains {needle}");
        }
    }

    #[test]
    fn the_ui_icons_match_icons_json() {
        let pattern = regex::Regex::new(r#""([A-Za-z]+)":(?:"([^"]*)"|\["([^"]*)","([^"]*)"\])"#).unwrap();
        let mut script_icons = std::collections::BTreeMap::new();
        for capture in pattern.captures_iter(UI_JS) {
            let name = capture[1].to_string();
            let (viewbox, path) = if capture.get(2).is_some() {
                ("0 0 24 24".to_string(), capture[2].to_string())
            } else {
                (capture[3].to_string(), capture[4].to_string())
            };
            script_icons.insert(name, (viewbox, path));
        }
        assert_eq!(script_icons.len(), 24, "the built-in icon count");
        let catalog: serde_json::Value =
            serde_json::from_slice(&std::fs::read(repo_path("frontend/public/assets/icons.json")).unwrap()).unwrap();
        let entries = catalog.as_array().unwrap();
        for (name, (viewbox, path)) in &script_icons {
            let entry = entries
                .iter()
                .find(|entry| {
                    entry["keys"]
                        .as_array()
                        .is_some_and(|keys| keys.iter().any(|key| key.as_str() == Some(name.as_str())))
                })
                .unwrap_or_else(|| panic!("{name} is not a key in icons.json"));
            assert_eq!(path.as_str(), entry["path"].as_str().unwrap(), "{name} path");
            assert_eq!(
                viewbox.as_str(),
                entry.get("viewport").and_then(serde_json::Value::as_str).unwrap_or("0 0 24 24"),
                "{name} viewBox"
            );
        }
    }

    #[tokio::test]
    async fn the_list_is_empty_with_plugins_off() {
        let dir = TempDir::new().unwrap();
        let config = Config { storage_dir: dir.path().to_string_lossy().to_string(), ..Config::default() };
        let router = plugins_ui_api_register_unprotected().with_state(create_test_app_state(config));
        let (status, _, body) = get_with(&router, "/plugins/ui", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(serde_json::from_slice::<Vec<PluginUiDto>>(&body).unwrap(), Vec::new());
    }
}
