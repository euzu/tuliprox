use super::{
    group_playback_support::{first_segment_url, GroupPlaybackEnv},
    support::FakeOriginMode,
};
use crate::{
    api::endpoints::{me_playback_api::player_stream_api_register, me_player_api::me_player_api_register},
    model::{ApiProxyConfig, Config},
};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::Response,
};
use shared::model::{
    ProxyType, UserId, WebAuthConfigDto, WebPlayerErrorDto, WebPlayerModeDto, WebPlayerRefusalDto, WebPlayerSessionDto,
    WebUiConfigDto,
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tower::ServiceExt;

const CLIENT: &str = r#"{"hls":true,"containers":["mp4"],"video":["h264"],"audio":["aac"]}"#;

struct PlayerEnv {
    env: GroupPlaybackEnv,
    router: axum::Router,
    token: String,
}

impl PlayerEnv {
    /// The viewer of `env`, allowed to use the web player and with playlist addresses that redirect to the provider.
    fn new(mut env: GroupPlaybackEnv, max_streams: u16, allowed: bool) -> Self {
        let web_ui = WebUiConfigDto {
            enabled: true,
            user_ui_enabled: true,
            player_api_enabled: Some(true),
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "test".to_string(),
                secret: "test-secret".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut config: Config = (**env.app_state.app_config.config.load()).clone();
        config.web_ui = Some((&web_ui).into());
        config.web_player = Some(crate::model::WebPlayerConfig { max_streams, max_conversions: 0 });
        env.app_state.app_config.config.store(Arc::new(config));

        let mut api_proxy: ApiProxyConfig =
            env.app_state.app_config.api_proxy.load().as_ref().expect("api proxy").as_ref().clone();
        for user in api_proxy.user.iter_mut().flat_map(|target| target.credentials.iter_mut()) {
            let user = Arc::make_mut(user);
            user.ui_enabled = true;
            user.proxy = ProxyType::Redirect;
            user.player_features.api_enabled = Some(true);
            user.player_features.web_player = allowed;
        }
        env.app_state.app_config.set_api_proxy(api_proxy).expect("api proxy");

        let config = env.app_state.app_config.config.load();
        let auth = config.web_ui.as_ref().and_then(|ui| ui.auth.as_ref()).expect("auth");
        let token = crate::auth::create_jwt_api_user(auth, "viewer", UserId::api("viewer")).expect("token");
        let router =
            me_player_api_register("").merge(player_stream_api_register("")).with_state(Arc::clone(&env.app_state));
        env.router = env.router.merge(router.clone());
        Self { env, router, token }
    }

    async fn send(&self, method: &str, uri: &str, body: String) -> Response {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Content-Type", "application/json")
            .body(Body::from(body))
            .expect("request");
        request.extensions_mut().insert(axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
        self.router.clone().oneshot(request).await.expect("response")
    }

    async fn start(&self, virtual_id: u32, replaces: Option<&str>) -> Response {
        let replaces = serde_json::to_string(&replaces).expect("json");
        let body = format!(r#"{{"virtual_id":{virtual_id},"client":{CLIENT},"replaces":{replaces}}}"#);
        self.send("POST", "/api/v1/me/player/sessions", body).await
    }

    async fn started(&self, virtual_id: u32, replaces: Option<&str>) -> WebPlayerSessionDto {
        let response = self.start(virtual_id, replaces).await;
        assert_eq!(response.status(), StatusCode::OK);
        serde_json::from_str(&GroupPlaybackEnv::response_text(response).await).expect("session")
    }

    async fn stop(&self, session: &WebPlayerSessionDto) -> StatusCode {
        self.send("DELETE", &format!("/api/v1/me/player/sessions/{}", session.session_id), String::new()).await.status()
    }

    async fn beat(&self, session: &WebPlayerSessionDto) -> StatusCode {
        let uri = format!("/api/v1/me/player/sessions/{}/heartbeat", session.session_id);
        self.send("POST", &uri, String::new()).await.status()
    }

    async fn wait_for_free_slots(&self) {
        for _ in 0..100 {
            if self.env.slots_in_use() == 0 && self.env.active_session_vids("viewer").await.is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!(
            "{} provider slots and sessions {:?} stay open",
            self.env.slots_in_use(),
            self.env.active_session_vids("viewer").await
        );
    }
}

async fn refusal(response: Response) -> (StatusCode, WebPlayerRefusalDto) {
    let status = response.status();
    let error: WebPlayerErrorDto =
        serde_json::from_str(&GroupPlaybackEnv::response_text(response).await).expect("refusal");
    (status, error.error)
}

#[tokio::test]
async fn an_hls_channel_plays_through_the_session_address_and_ends_with_it() {
    let env = GroupPlaybackEnv::builder(&["solis"]).hls().origin_mode("solis", FakeOriginMode::HlsAdvancing);
    let player = PlayerEnv::new(env.build().await, 2, true);

    let session = player.started(player.env.group_vid, None).await;
    assert_eq!(session.mode, WebPlayerModeDto::Hls);
    assert!(session.is_live);
    assert_eq!(player.env.origin_hits("solis"), 0, "a start asks no provider");

    let manifest = player.env.get(&session.url).await;
    assert_eq!(manifest.status(), StatusCode::OK, "a user with redirect addresses is served by this server");
    let manifest = GroupPlaybackEnv::response_text(manifest).await;
    assert!(manifest.starts_with("#EXTM3U"), "{manifest}");
    assert_eq!(player.env.get(&first_segment_url(&manifest)).await.status(), StatusCode::OK);
    assert_eq!(player.beat(&session).await, StatusCode::NO_CONTENT);

    assert_eq!(player.stop(&session).await, StatusCode::NO_CONTENT);
    player.wait_for_free_slots().await;
    assert_eq!(player.env.get(&session.url).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(player.beat(&session).await, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_full_server_refuses_and_the_next_title_takes_the_own_place() {
    let env = GroupPlaybackEnv::builder(&["solis"]).hls().build().await;
    let player = PlayerEnv::new(env, 1, true);
    let first = player.started(player.env.group_vid, None).await;

    let full = player.start(player.env.group_vid, None).await;
    assert_eq!(full.headers().get("retry-after").and_then(|value| value.to_str().ok()), Some("30"));
    assert_eq!(refusal(full).await, (StatusCode::SERVICE_UNAVAILABLE, WebPlayerRefusalDto::PlacesTaken));

    let second = player.started(player.env.group_vid, Some(&first.session_id)).await;
    assert_eq!(player.beat(&first).await, StatusCode::NOT_FOUND);
    assert_eq!(player.beat(&second).await, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn titles_the_user_may_not_play_are_refused_before_a_place_is_taken() {
    let env = GroupPlaybackEnv::builder(&["solis"]).hls().build().await;
    let player = PlayerEnv::new(env, 1, false);
    let refused = refusal(player.start(player.env.group_vid, None).await).await;
    assert_eq!(refused, (StatusCode::FORBIDDEN, WebPlayerRefusalDto::FeatureDisabled));

    let env = GroupPlaybackEnv::builder(&["solis"]).hls().build().await;
    let player = PlayerEnv::new(env, 1, true);
    let refused = refusal(player.start(999_999, None).await).await;
    assert_eq!(refused, (StatusCode::NOT_FOUND, WebPlayerRefusalDto::NotFound));
    player.started(player.env.group_vid, None).await;
}

#[tokio::test]
async fn a_session_of_a_user_who_lost_the_right_stops_serving() {
    let env = GroupPlaybackEnv::builder(&["solis"]).hls().origin_mode("solis", FakeOriginMode::HlsAdvancing);
    let player = PlayerEnv::new(env.build().await, 1, true);
    let session = player.started(player.env.group_vid, None).await;

    let mut api_proxy: ApiProxyConfig =
        player.env.app_state.app_config.api_proxy.load().as_ref().expect("api proxy").as_ref().clone();
    for user in api_proxy.user.iter_mut().flat_map(|target| target.credentials.iter_mut()) {
        Arc::make_mut(user).player_features.web_player = false;
    }
    player.env.app_state.app_config.set_api_proxy(api_proxy).expect("api proxy");
    assert_eq!(player.env.get(&session.url).await.status(), StatusCode::FORBIDDEN);
    assert_eq!(player.env.origin_hits("solis"), 0);
}
