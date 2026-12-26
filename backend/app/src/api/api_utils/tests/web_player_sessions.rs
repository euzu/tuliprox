use super::{
    group_playback_support::{first_segment_url, member_ts, GroupPlaybackEnv},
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
        config.web_player =
            Some(crate::model::WebPlayerConfig { max_streams, max_conversions: 0, ..Default::default() });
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
    assert_eq!(player.beat(&session).await, StatusCode::NOT_FOUND);
    assert_eq!(player.env.get(&session.url).await.status(), StatusCode::NOT_FOUND, "the page's next report ends it");
}

/// `seconds` of video with a keyframe and two clock values each second.
fn clocked_ts(seconds: u64) -> Vec<u8> {
    let clock = |half_seconds: u64| {
        let base = half_seconds * 45_000;
        let mut packet = vec![0x47, 0x01, 0x00, 0x20, 183, 0x10];
        // The 33 bits of the clock start at the top; the last one is always zero here.
        packet.extend_from_slice(&u32::try_from(base >> 1).expect("short stream").to_be_bytes());
        packet.extend([0x7E, 0]);
        packet.resize(188, 0xFF);
        packet
    };
    (0..seconds)
        .flat_map(|second| [member_ts(0x100, 4), clock(second * 2), clock(second * 2 + 1)])
        .collect::<Vec<_>>()
        .concat()
}

#[tokio::test]
async fn a_transport_stream_is_cut_into_segments_for_its_session() {
    let env = GroupPlaybackEnv::builder(&["solis"]).origin_mode("solis", FakeOriginMode::TsThenStall(clocked_ts(9)));
    let player = PlayerEnv::new(env.build().await, 1, true);

    let session = player.started(player.env.group_vid, None).await;
    assert_eq!(session.mode, WebPlayerModeDto::Hls);

    let playlist = GroupPlaybackEnv::response_text(player.env.get(&session.url).await).await;
    assert!(playlist.starts_with("#EXTM3U"), "{playlist}");
    assert!(playlist.contains("#EXTINF:2.") && playlist.contains("seg-0.ts"), "{playlist}");
    let folder = session.url.rsplit_once('/').expect("folder").0;
    let segment = player.env.get(&format!("{folder}/seg-0.ts")).await;
    assert_eq!(segment.status(), StatusCode::OK);
    assert_eq!(segment.headers()["content-type"], "video/mp2t");
    let bytes = axum::body::to_bytes(segment.into_body(), 1 << 20).await.expect("segment");
    assert_eq!((bytes.len() % 188, &bytes[..3]), (0, &[0x47, 0x40, 0x00][..]), "starts with the program table");
    assert_eq!(player.env.get(&format!("{folder}/seg-99.ts")).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(player.env.origin_hits("solis"), 1, "players of the session share one connection");

    assert_eq!(player.stop(&session).await, StatusCode::NO_CONTENT);
    player.wait_for_free_slots().await;
    assert_eq!(player.env.get(&session.url).await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_source_without_a_stream_gives_the_place_back() {
    let env = GroupPlaybackEnv::builder(&["solis"]).origin_mode("solis", FakeOriginMode::EmptyBody);
    let player = PlayerEnv::new(env.build().await, 1, true);
    for _ in 0..2 {
        let session = player.started(player.env.group_vid, None).await;
        let refused = refusal(player.env.get(&session.url).await).await;
        assert_eq!(refused, (StatusCode::BAD_GATEWAY, WebPlayerRefusalDto::SourceFailed));
        player.wait_for_free_slots().await;
        assert_eq!(player.stop(&session).await, StatusCode::NO_CONTENT);
    }
}

#[tokio::test]
async fn the_next_channel_does_not_wait_for_a_silent_one() {
    let env = GroupPlaybackEnv::builder(&["solis"]).origin_mode("solis", FakeOriginMode::Silent);
    let player = PlayerEnv::new(env.build().await, 1, true);
    let silent = player.started(player.env.group_vid, None).await;
    let waiting = player.env.get(&silent.url);
    let next = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        player.started(player.env.group_vid, Some(&silent.session_id)).await
    };
    let (ended, next) = tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(waiting, next) })
        .await
        .expect("nobody waits for the silent channel");
    assert_eq!(ended.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(player.stop(&next).await, StatusCode::NO_CONTENT);
    player.wait_for_free_slots().await;
}
