use axum::{
    extract::{Request, State},
    http::{header, HeaderMap},
    middleware::Next,
    response::Response,
};
use shared::model::{
    HEADER_TULIPROX_FALLBACK, HEADER_TULIPROX_PLAYER_API_PATH, HEADER_TULIPROX_REJECTION, HEADER_TULIPROX_STREAM_UID,
};
use std::sync::Arc;

#[derive(Clone)]
pub(crate) struct SameOriginPolicy {
    pub(crate) prefixes: Arc<[String]>,
    pub(crate) exempt: Arc<[String]>,
}

fn matches_path_prefix(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Checks that a present `Origin` header matches the `Host` header or `allowed_origins`.
/// Requests without an `Origin` header (non-browser clients) are allowed.
pub(crate) fn origin_allowed(headers: &HeaderMap, allowed_origins: &[String]) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    let origin = origin.trim().trim_end_matches('/');
    if allowed_origins.iter().any(|allowed| allowed.eq_ignore_ascii_case(origin)) {
        return true;
    }
    let origin_authority = origin.split_once("://").map(|(_, authority)| authority).filter(|a| !a.is_empty());
    let host = headers.get(header::HOST).and_then(|host| host.to_str().ok()).map(str::trim);
    matches!((origin_authority, host), (Some(authority), Some(host)) if authority.eq_ignore_ascii_case(host))
}

pub(crate) fn create_cors_layer<const N: usize>(methods: [axum::http::Method; N]) -> tower_http::cors::CorsLayer {
    tower_http::cors::CorsLayer::new()
        .allow_origin(tower_http::cors::Any)
        .allow_methods(methods)
        .allow_headers(tower_http::cors::Any)
        .expose_headers([
            axum::http::header::ETAG,
            axum::http::HeaderName::from_static(super::endpoints::list_etag::HEADER_DELTA),
            axum::http::HeaderName::from_static(super::endpoints::list_etag::HEADER_DELTA_BASE),
            axum::http::HeaderName::from_static(HEADER_TULIPROX_FALLBACK),
            axum::http::HeaderName::from_static(HEADER_TULIPROX_REJECTION),
            axum::http::HeaderName::from_static(HEADER_TULIPROX_STREAM_UID),
            axum::http::HeaderName::from_static(HEADER_TULIPROX_PLAYER_API_PATH),
        ])
        .max_age(std::time::Duration::from_hours(1))
}

/// Drops the allow-origin header at and below `policy.prefixes` except on `policy.exempt` routes,
/// so that only the serving origin can read the admin API while no login guards it.
pub(crate) async fn same_origin_only(State(policy): State<SameOriginPolicy>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let restricted = policy.prefixes.iter().any(|prefix| matches_path_prefix(path, prefix))
        && !policy.exempt.iter().any(|prefix| matches_path_prefix(path, prefix));
    let mut response = next.run(req).await;
    if restricted {
        response.headers_mut().remove(header::ACCESS_CONTROL_ALLOW_ORIGIN);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::create_cors_layer;
    use axum::{
        body::Body,
        http::{header, Method, Request, StatusCode},
        response::IntoResponse,
        routing::get,
        Router,
    };
    use shared::model::{
        HEADER_TULIPROX_FALLBACK, HEADER_TULIPROX_PLAYER_API_PATH, HEADER_TULIPROX_REJECTION,
        HEADER_TULIPROX_STREAM_UID,
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn cors_exposes_fallback_and_rejection_headers() {
        let app = Router::new()
            .route("/test", get(|| async { StatusCode::OK.into_response() }))
            .layer(create_cors_layer([Method::GET]));

        let request = Request::builder()
            .method(Method::GET)
            .uri("/test")
            .header(header::ORIGIN, "http://example.com")
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let expose = response
            .headers()
            .get(header::ACCESS_CONTROL_EXPOSE_HEADERS)
            .expect("access-control-expose-headers present")
            .to_str()
            .unwrap();

        assert!(
            expose.contains(HEADER_TULIPROX_FALLBACK),
            "expected expose headers to contain {HEADER_TULIPROX_FALLBACK}, got {expose}"
        );
        assert!(
            expose.contains(HEADER_TULIPROX_REJECTION),
            "expected expose headers to contain {HEADER_TULIPROX_REJECTION}, got {expose}"
        );
        assert!(
            expose.contains(HEADER_TULIPROX_STREAM_UID),
            "expected expose headers to contain {HEADER_TULIPROX_STREAM_UID}, got {expose}"
        );
        let names: Vec<_> = expose.split(',').map(str::trim).collect();
        assert!(
            names.contains(&"etag") && names.contains(&"im"),
            "a player reads the tag and the delta kind: {expose}"
        );
        assert!(
            expose.contains(HEADER_TULIPROX_PLAYER_API_PATH),
            "expected expose headers to contain {HEADER_TULIPROX_PLAYER_API_PATH}, got {expose}"
        );
    }

    #[tokio::test]
    async fn cors_allows_delete_method() {
        let app = Router::new()
            .route("/test", get(|| async { StatusCode::OK.into_response() }))
            .layer(create_cors_layer([Method::GET, Method::POST, Method::DELETE]));

        let request = Request::builder()
            .method(Method::OPTIONS)
            .uri("/test")
            .header(header::ORIGIN, "http://example.com")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "DELETE")
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let allow_methods = response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_METHODS)
            .expect("access-control-allow-methods present")
            .to_str()
            .unwrap();

        assert!(allow_methods.contains("DELETE"), "expected allow methods to contain DELETE, got {allow_methods}");
    }

    #[tokio::test]
    async fn same_origin_only_matches_whole_path_segments() {
        let policy = super::SameOriginPolicy {
            prefixes: vec!["/api/v1".to_string()].into(),
            exempt: vec!["/api/v1/player/stream".to_string()].into(),
        };
        let app = Router::new()
            .fallback(|| async { StatusCode::OK })
            .layer(create_cors_layer([Method::GET]))
            .layer(axum::middleware::from_fn_with_state(policy, super::same_origin_only));

        for (uri, expected) in [
            ("/api/v1", None),
            ("/api/v1/status", None),
            ("/api/v1x", Some("*")),
            ("/api/v1/player/stream/id/file.mp4", Some("*")),
            ("/api/v1/player/streamx/id", None),
        ] {
            let request =
                Request::builder().uri(uri).header(header::ORIGIN, "https://web.example").body(Body::empty()).unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            let origin = response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).and_then(|v| v.to_str().ok());
            assert_eq!(origin, expected, "{uri}");
        }
    }
}
