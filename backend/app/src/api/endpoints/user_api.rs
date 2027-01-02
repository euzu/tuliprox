use crate::{
    api::{
        api_utils::{get_user_target_by_username, get_username_from_auth_header, try_unwrap_body},
        auth_middleware::validator_api_user,
        model::AppState,
    },
    auth::AuthBearer,
    model::{AppConfig, ConfigTarget, PlaylistXtreamCategory},
    repository::{
        iter_raw_m3u_target_playlist, load_user_bouquet, load_user_category_order, save_user_bouquet,
        xtream_get_playlist_categories,
    },
};
use axum::response::IntoResponse;
use bytes::Bytes;
use futures::{stream, StreamExt};
use log::error;
use shared::{
    model::{PlaylistBouquetDto, TargetType, XtreamCluster},
    utils::concat_path_leading_slash,
};
use std::{collections::HashSet, sync::Arc};

fn get_categories_from_xtream(categories: Option<Vec<PlaylistXtreamCategory>>) -> Vec<String> {
    let mut groups: Vec<String> = Vec::new();
    if let Some(cats) = categories {
        for category in cats {
            groups.push(category.name.clone());
        }
    }
    groups
}

async fn get_categories_from_m3u_playlist(
    target: &ConfigTarget,
    config: &AppConfig,
    user: &crate::model::ProxyUserCredentials,
) -> Vec<Arc<str>> {
    let mut groups = Vec::new();
    if let Some(mut iter) = iter_raw_m3u_target_playlist(config, target, None).await {
        let mut unique_groups = HashSet::new();
        while let Some(item) = iter.next().await {
            match item {
                Ok(item) => {
                    if !user.allows_item_type(item.item_type) {
                        continue;
                    }
                    if unique_groups.insert(item.group.clone()) {
                        groups.push(item.group.clone());
                    }
                }
                Err(err) => {
                    error!("Failed to read M3U playlist for categories: {err}");
                }
            }
        }
    }
    groups
}

async fn playlist_categories(
    AuthBearer(token): AuthBearer,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl axum::response::IntoResponse + Send {
    if let Some(username) = get_username_from_auth_header(&token, &app_state) {
        if let Some((user, target)) = get_user_target_by_username(username.as_str(), &app_state) {
            if user.permission_denied(&app_state.app_config) {
                return axum::http::StatusCode::FORBIDDEN.into_response();
            }
            let target_name = &target.name;
            let xtream_stream = if target.has_output(TargetType::Xtream) {
                let live_categories = if user.allows_cluster(XtreamCluster::Live) {
                    get_categories_from_xtream(
                        xtream_get_playlist_categories(&app_state.app_config, target_name, XtreamCluster::Live).await,
                    )
                } else {
                    Vec::new()
                };
                let vod_categories = if user.allows_cluster(XtreamCluster::Video) {
                    get_categories_from_xtream(
                        xtream_get_playlist_categories(&app_state.app_config, target_name, XtreamCluster::Video).await,
                    )
                } else {
                    Vec::new()
                };
                let series_categories = if user.allows_cluster(XtreamCluster::Series) {
                    get_categories_from_xtream(
                        xtream_get_playlist_categories(&app_state.app_config, target_name, XtreamCluster::Series).await,
                    )
                } else {
                    Vec::new()
                };
                stream::iter(vec![
                    Ok::<Bytes, String>(Bytes::from(r#"{"live": "#)),
                    Ok::<Bytes, String>(Bytes::from(
                        serde_json::to_string(&live_categories).unwrap_or("[]".to_string()),
                    )),
                    Ok::<Bytes, String>(Bytes::from(r#", "vod": "#.to_string())),
                    Ok::<Bytes, String>(Bytes::from(
                        serde_json::to_string(&vod_categories).unwrap_or("[]".to_string()),
                    )),
                    Ok::<Bytes, String>(Bytes::from(r#", "series": "#)),
                    Ok::<Bytes, String>(Bytes::from(
                        serde_json::to_string(&series_categories).unwrap_or("[]".to_string()),
                    )),
                    Ok::<Bytes, String>(Bytes::from(r"}")),
                ])
            } else {
                stream::iter(vec![Ok::<Bytes, String>(Bytes::from(r#"{"live":[],"vod":[],"series":[]}"#))])
            };

            let m3u_stream = if target.has_output(TargetType::M3u) {
                // One list for all item types; the per-item permission check happens inside.
                let live_categories = get_categories_from_m3u_playlist(&target, &app_state.app_config, &user).await;
                stream::iter(vec![
                    Ok::<Bytes, String>(Bytes::from(r#"{"live": "#)),
                    Ok::<Bytes, String>(Bytes::from(
                        serde_json::to_string(&live_categories).unwrap_or("[]".to_string()),
                    )),
                    Ok::<Bytes, String>(Bytes::from(r#","vod":[],"series":[]}"#)),
                ])
            } else {
                stream::iter(vec![Ok::<Bytes, String>(Bytes::from(r#"{"live":[],"vod":[],"series":[]}"#))])
            };

            let json_stream = stream::once(async { Ok::<Bytes, String>(Bytes::from(r#"{"xtream": "#)) })
                .chain(xtream_stream)
                .chain(stream::once(async { Ok::<Bytes, String>(Bytes::from(r#", "m3u": "#)) }))
                .chain(m3u_stream)
                .chain(stream::once(async { Ok::<Bytes, String>(Bytes::from("}")) }));

            return try_unwrap_body!(axum::response::Response::builder()
                .status(axum::http::StatusCode::OK)
                .header("Content-Type", mime::APPLICATION_JSON.to_string())
                .body(axum::body::Body::from_stream(json_stream)));
        } else if app_state.app_config.get_user_credentials(&username).is_some() {
            // User exists in api_proxy but their target is not yet loaded in sources
            // (playlist not downloaded yet). Return empty categories instead of Forbidden.
            const EMPTY_CLUSTER: &str = r#"{"live":[],"vod":[],"series":[]}"#;
            let body = format!(r#"{{"xtream": {EMPTY_CLUSTER}, "m3u": {EMPTY_CLUSTER}}}"#);
            return try_unwrap_body!(axum::response::Response::builder()
                .status(axum::http::StatusCode::OK)
                .header("Content-Type", mime::APPLICATION_JSON.to_string())
                .body(axum::body::Body::from(body)));
        }
    }
    axum::http::StatusCode::FORBIDDEN.into_response()
}

async fn save_playlist_bouquet(
    AuthBearer(token): AuthBearer,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    axum::extract::Json(bouquet): axum::extract::Json<PlaylistBouquetDto>,
) -> impl axum::response::IntoResponse + Send {
    if let Some(username) = get_username_from_auth_header(&token, &app_state) {
        if let Some((user, target)) = get_user_target_by_username(username.as_str(), &app_state) {
            if user.permission_denied(&app_state.app_config) {
                return axum::http::StatusCode::FORBIDDEN.into_response();
            }
            match save_user_bouquet(&app_state.app_config, &target.name, &username, &bouquet).await {
                Ok(()) => {
                    return axum::http::StatusCode::OK.into_response();
                }
                Err(err) => {
                    error!("Saving bouquet for {username} failed: {err}");
                    return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            }
        }
    }
    axum::http::StatusCode::FORBIDDEN.into_response()
}

async fn playlist_bouquet(
    AuthBearer(token): AuthBearer,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl axum::response::IntoResponse + Send {
    if let Some(username) = get_username_from_auth_header(&token, &app_state) {
        if let Some((user, _target)) = get_user_target_by_username(username.as_str(), &app_state) {
            if user.permission_denied(&app_state.app_config) {
                return axum::http::StatusCode::FORBIDDEN.into_response();
            }
            let loaded = match (
                load_user_bouquet(&app_state.app_config, &username, TargetType::Xtream).await,
                load_user_bouquet(&app_state.app_config, &username, TargetType::M3u).await,
                load_user_category_order(&app_state.app_config, &username, TargetType::Xtream).await,
                load_user_category_order(&app_state.app_config, &username, TargetType::M3u).await,
            ) {
                (Ok(xtream), Ok(m3u), Ok(xtream_order), Ok(m3u_order)) => (xtream, m3u, xtream_order, m3u_order),
                (Err(err), _, _, _) | (_, Err(err), _, _) | (_, _, Err(err), _) | (_, _, _, Err(err)) => {
                    // The editor must not offer a selection that would overwrite an unreadable file.
                    error!("Loading bouquet for {username} failed: {err}");
                    return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            };
            let (xtream_mode, xtream) = loaded.0.unzip();
            let (m3u_mode, m3u) = loaded.1.unzip();
            return axum::Json(PlaylistBouquetDto {
                xtream,
                m3u,
                xtream_mode: xtream_mode.unwrap_or_default(),
                m3u_mode: m3u_mode.unwrap_or_default(),
                xtream_order: loaded.2,
                m3u_order: loaded.3,
            })
            .into_response();
        }
    }
    try_unwrap_body!(axum::response::Response::builder()
        .status(axum::http::StatusCode::OK)
        .header("Content-Type", mime::APPLICATION_JSON.to_string())
        .body(axum::body::Body::from("{}")))
}

pub fn user_api_register(app_state: &Arc<AppState>, web_ui_path: &str) -> axum::Router<Arc<AppState>> {
    axum::Router::new().nest(
        &concat_path_leading_slash(web_ui_path, "/api/v1/user"),
        axum::Router::new()
            .route("/playlist/categories", axum::routing::get(playlist_categories))
            .route("/playlist/bouquet", axum::routing::get(playlist_bouquet).post(save_playlist_bouquet))
            .route_layer(axum::middleware::from_fn_with_state(Arc::clone(app_state), validator_api_user)),
    )

    // cfg.service(web::scope("/api/v1/user")
    //     .wrap(HttpAuthentication::with_fn(validator_user))
    //     .wrap(Compress::default())
    //     .route("/playlist/categories", web::get().to(playlist_categories))
    //     .route("/playlist/bouquet", web::get().to(playlist_bouquet))
    //     .route("/playlist/bouquet", web::post().to(save_playlist_bouquet)));
}

#[cfg(test)]
mod tests {
    use super::user_api_register;
    use crate::{api::model::create_test_app_state, model::Config};
    use axum::{
        body::Body,
        http::{header, Method, Request, StatusCode},
    };
    use std::sync::Arc;
    use tower::ServiceExt;

    #[tokio::test]
    async fn user_bouquet_routes_reject_unauthenticated_and_wrong_tokens() {
        let state = create_test_app_state(Config::default());
        let router = user_api_register(&state, "")
            .layer(axum::extract::connect_info::MockConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 12345))))
            .with_state(Arc::clone(&state));

        for (method, uri, body) in [
            (Method::GET, "/api/v1/user/playlist/bouquet", Body::empty()),
            (Method::POST, "/api/v1/user/playlist/bouquet", Body::from("{}")),
        ] {
            let unauth = router
                .clone()
                .oneshot(Request::builder().method(method.clone()).uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED, "{method} {uri} without auth");

            let wrong_token = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method.clone())
                        .uri(uri)
                        .header(header::AUTHORIZATION, "Bearer invalid.jwt.token")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(body)
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(wrong_token.status(), StatusCode::UNAUTHORIZED, "{method} {uri} with invalid token");
        }
    }
}
