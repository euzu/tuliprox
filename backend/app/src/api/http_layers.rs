use crate::model::Config;
use axum::{
    extract::{Request, State},
    http::{header, HeaderMap},
    middleware::Next,
    response::Response,
};
use shared::model::{
    HEADER_TULIPROX_FALLBACK, HEADER_TULIPROX_PLAYER_API_PATH, HEADER_TULIPROX_REJECTION, HEADER_TULIPROX_STREAM_UID,
};
use std::{net::IpAddr, sync::Arc};
use tuliprox_core::model::fingerprint::is_trusted_proxy;

#[derive(Clone)]
pub(crate) struct SameOriginPolicy {
    pub(crate) prefixes: Arc<[String]>,
    pub(crate) exempt: Arc<[String]>,
}

fn matches_path_prefix(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether the authority of the `Origin` header names `host`.
fn origin_names_host(headers: &HeaderMap, host: &str) -> bool {
    headers
        .get(header::ORIGIN)
        .and_then(|origin| origin.to_str().ok())
        .and_then(|origin| origin.trim().trim_end_matches('/').split_once("://"))
        .is_some_and(|(_, authority)| !authority.is_empty() && authority.eq_ignore_ascii_case(host.trim()))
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
    allowed_origins.iter().any(|allowed| allowed.eq_ignore_ascii_case(origin))
        || headers
            .get(header::HOST)
            .and_then(|host| host.to_str().ok())
            .is_some_and(|host| origin_names_host(headers, host))
}

/// Origin rule of the websockets while no login guards them. The MCP allow list counts here too. A proxy that
/// rewrites `Host` can name the public host in `X-Forwarded-Host`, which a browser cannot set on a websocket
/// and which only counts from a trusted proxy.
pub(crate) fn websocket_origin_allowed(config: &Config, headers: &HeaderMap, peer: IpAddr) -> bool {
    let allowed_origins = config.mcp.as_ref().map_or(&[][..], |mcp| mcp.allowed_origins.as_slice());
    if origin_allowed(headers, allowed_origins) {
        return true;
    }
    is_trusted_proxy(peer)
        && headers
            .get("x-forwarded-host")
            .and_then(|hosts| hosts.to_str().ok())
            .and_then(|hosts| hosts.split(',').next())
            .is_some_and(|host| origin_names_host(headers, host))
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

    /// Upgrade status of both websockets for a request whose peer address is `peer`.
    async fn upgrade_statuses(
        config: crate::model::Config,
        web_auth_enabled: bool,
        peer: &str,
        headers: &[(&'static str, &'static str)],
    ) -> [u16; 2] {
        use axum::extract::ConnectInfo;
        use std::net::SocketAddr;
        use tokio_tungstenite::{
            connect_async,
            tungstenite::{client::IntoClientRequest as _, Error as TungError},
        };

        let state = crate::api::model::create_test_app_state(config);
        let peer: SocketAddr = peer.parse().expect("peer address");
        let router = axum::Router::new()
            .merge(crate::api::endpoints::websocket_api::ws_api_register(web_auth_enabled, ""))
            .merge(crate::api::endpoints::log_ws_api::log_ws_api_register(web_auth_enabled, ""))
            .layer(axum::middleware::from_fn(
                move |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
                    req.extensions_mut().insert(ConnectInfo(peer));
                    next.run(req).await
                },
            ))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>()).await.expect("serve");
        });

        let mut statuses = [0; 2];
        for (status, path) in statuses.iter_mut().zip(["ws", "ws/logs"]) {
            let mut request = format!("ws://{addr}/{path}").into_client_request().expect("request");
            for (name, value) in headers {
                request.headers_mut().insert(*name, value.parse().expect("header value"));
            }
            *status = match connect_async(request).await {
                Ok((_, response)) => response.status().as_u16(),
                Err(TungError::Http(response)) => response.status().as_u16(),
                Err(err) => panic!("upgrade of {path} failed: {err}"),
            };
        }
        server.abort();
        statuses
    }

    const REWRITTEN_HOST: [(&str, &str); 2] =
        [("origin", "https://tv.example.com"), ("x-forwarded-host", "tv.example.com, inner:8901")];

    #[tokio::test]
    async fn websocket_accepts_the_forwarded_host_of_a_trusted_proxy_only() {
        let config = crate::model::Config::default;
        assert_eq!(upgrade_statuses(config(), false, "127.0.0.1:4000", &REWRITTEN_HOST).await, [101, 101]);
        assert_eq!(upgrade_statuses(config(), false, "203.0.113.9:4000", &REWRITTEN_HOST).await, [403, 403]);
        let other = [("origin", "https://evil.example"), ("x-forwarded-host", "tv.example.com")];
        assert_eq!(upgrade_statuses(config(), false, "127.0.0.1:4000", &other).await, [403, 403]);
    }

    #[tokio::test]
    async fn websocket_accepts_origins_of_the_mcp_allow_list() {
        let config = || {
            let mcp = shared::model::McpConfigDto {
                allowed_origins: vec!["https://dash.example.com".to_string()],
                ..Default::default()
            };
            crate::model::Config { mcp: Some((&mcp).into()), ..Default::default() }
        };
        let listed = [("origin", "https://dash.example.com")];
        assert_eq!(upgrade_statuses(config(), false, "203.0.113.9:4000", &listed).await, [101, 101]);
        let unlisted = [("origin", "https://evil.example")];
        assert_eq!(upgrade_statuses(config(), false, "203.0.113.9:4000", &unlisted).await, [403, 403]);
    }

    #[tokio::test]
    async fn websocket_leaves_the_origin_to_the_token_with_web_auth() {
        let foreign = [("origin", "https://evil.example")];
        let config = crate::model::Config::default();
        assert_eq!(upgrade_statuses(config, true, "203.0.113.9:4000", &foreign).await, [101, 101]);
    }
}
