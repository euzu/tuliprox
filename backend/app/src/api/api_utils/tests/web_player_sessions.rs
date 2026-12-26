use super::{
    group_playback_support::{disable_burst, first_segment_url, has_pid, member_ts, read_body_until, GroupPlaybackEnv},
    support::FakeOriginMode,
};
use crate::{
    api::endpoints::{
        me_playback_api::player_stream_api_register,
        me_player_api::me_player_api_register,
        v1_api_playlist::{v1_api_playlist_register_protected, v1_api_playlist_register_with_permissions},
    },
    model::{ApiProxyConfig, Config},
};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::Response,
};
use shared::model::{
    permission::Permission, FailoverGroupRuntimeConfig, ProxyType, UserId, WebAuthConfigDto, WebPlayerErrorDto,
    WebPlayerModeDto, WebPlayerRefusalDto, WebPlayerSessionDto, WebUiConfigDto,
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
        let router = me_player_api_register("")
            .merge(player_stream_api_register(""))
            .merge(v1_api_playlist_register_protected(axum::Router::new()))
            .with_state(Arc::clone(&env.app_state));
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

    fn update_viewer(&self, mut mutator: impl FnMut(&mut crate::model::ProxyUserCredentials)) {
        let mut api_proxy: ApiProxyConfig =
            self.env.app_state.app_config.api_proxy.load().as_ref().expect("api proxy").as_ref().clone();
        for user in api_proxy.user.iter_mut().flat_map(|target| target.credentials.iter_mut()) {
            mutator(Arc::make_mut(user));
        }
        self.env.app_state.app_config.set_api_proxy(api_proxy).expect("api proxy");
    }

    async fn start(&self, virtual_id: u32, replaces: Option<&str>) -> Response {
        self.start_with_failed_sources(virtual_id, replaces, &[]).await
    }

    async fn start_with_failed_sources(
        &self,
        virtual_id: u32,
        replaces: Option<&str>,
        failed_sources: &[u32],
    ) -> Response {
        let body = if failed_sources.is_empty() {
            let replaces = serde_json::to_string(&replaces).expect("json");
            format!(r#"{{"virtual_id":{virtual_id},"client":{CLIENT},"replaces":{replaces}}}"#)
        } else {
            serde_json::json!({
                "virtual_id": virtual_id,
                "client": serde_json::from_str::<serde_json::Value>(CLIENT).expect("client"),
                "replaces": replaces,
                "failed_sources": failed_sources,
            })
            .to_string()
        };
        self.send("POST", "/api/v1/me/player/sessions", body).await
    }

    async fn started(&self, virtual_id: u32, replaces: Option<&str>) -> WebPlayerSessionDto {
        self.started_with_failed_sources(virtual_id, replaces, &[]).await.0
    }

    async fn started_with_failed_sources(
        &self,
        virtual_id: u32,
        replaces: Option<&str>,
        failed_sources: &[u32],
    ) -> (WebPlayerSessionDto, serde_json::Value) {
        let response = self.start_with_failed_sources(virtual_id, replaces, failed_sources).await;
        assert_eq!(response.status(), StatusCode::OK);
        let text = GroupPlaybackEnv::response_text(response).await;
        let json: serde_json::Value = serde_json::from_str(&text).expect("json");
        let dto: WebPlayerSessionDto = serde_json::from_str(&text).expect("session");
        (dto, json)
    }

    async fn started_with_avoid_sources(
        &self,
        virtual_id: u32,
        replaces: Option<&str>,
        avoid_sources: &[u32],
    ) -> WebPlayerSessionDto {
        let body = serde_json::json!({
            "virtual_id": virtual_id,
            "client": serde_json::from_str::<serde_json::Value>(CLIENT).expect("client"),
            "replaces": replaces,
            "avoid_sources": avoid_sources,
        })
        .to_string();
        let response = self.send("POST", "/api/v1/me/player/sessions", body).await;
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
async fn an_administrator_plays_an_entry_without_a_user_of_the_target() {
    const SESSIONS: &str = "/playlist/player/sessions";
    let env = GroupPlaybackEnv::builder(&["solis"]).hls().origin_mode("solis", FakeOriginMode::HlsAdvancing);
    let player = PlayerEnv::new(env.build().await, 1, false);
    // These routes ask for no sign-in, which is only so without web authentication.
    let mut config: Config = (**player.env.app_state.app_config.config.load()).clone();
    config.web_ui.as_mut().and_then(|web_ui| web_ui.auth.as_mut()).expect("auth").enabled = false;
    player.env.app_state.app_config.config.store(Arc::new(config));
    let target_id = player.env.target.id;
    let body = |target_id: u16, title: &str| format!(r#"{{"target_id":{target_id},{title},"client":{CLIENT}}}"#);
    let channel = format!(r#""virtual_id":{}"#, player.env.group_vid);

    for (target_id, title) in [(target_id + 1, channel.as_str()), (target_id, r#""recording_id":"r1""#)] {
        let refused = refusal(player.send("POST", SESSIONS, body(target_id, title)).await).await;
        assert_eq!(refused, (StatusCode::NOT_FOUND, WebPlayerRefusalDto::NotFound), "{title}");
    }

    let started = player.send("POST", SESSIONS, body(target_id, &channel)).await;
    assert_eq!(started.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(started.into_body(), usize::MAX).await.expect("body");
    let session: WebPlayerSessionDto = serde_json::from_slice(&bytes).expect("session");
    let manifest = player.env.get(&session.url).await;
    assert_eq!(manifest.status(), StatusCode::OK);

    let address = format!("{SESSIONS}/{}", session.session_id);
    let beat_address = format!("{address}/heartbeat");
    let beat = || player.send("POST", &beat_address, String::new());
    assert_eq!(beat().await.status(), StatusCode::NO_CONTENT);
    let full = player.send("POST", SESSIONS, body(target_id, &channel)).await;
    assert_eq!(full.status(), StatusCode::SERVICE_UNAVAILABLE, "counts like any other session");

    assert_eq!(player.send("DELETE", &address, String::new()).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(beat().await.status(), StatusCode::NOT_FOUND);
    assert_eq!(player.env.get(&session.url).await.status(), StatusCode::NOT_FOUND);
    player.wait_for_free_slots().await;
}

#[tokio::test]
async fn administrators_need_the_right_to_read_playlists_and_keep_to_their_own_sessions() {
    let env = GroupPlaybackEnv::builder(&["solis"]).hls().origin_mode("solis", FakeOriginMode::HlsAdvancing);
    let mut player = PlayerEnv::new(env.build().await, 2, false);
    let app_state = Arc::clone(&player.env.app_state);
    player.router = v1_api_playlist_register_with_permissions(axum::Router::new(), &app_state).with_state(app_state);
    let token = |name: &str, permission: Permission| {
        let config = player.env.app_state.app_config.config.load();
        let auth = config.web_ui.as_ref().and_then(|ui| ui.auth.as_ref()).expect("auth");
        crate::auth::create_jwt_web_user(auth, name, permission.into(), 0, UserId::from(format!("web:{name}").as_str()))
            .expect("token")
    };
    let (ann, bob) = (token("ann", Permission::PlaylistRead), token("bob", Permission::PlaylistRead));
    let reader = token("cid", Permission::EpgRead);

    let body =
        format!(r#"{{"target_id":{},"virtual_id":{},"client":{CLIENT}}}"#, player.env.target.id, player.env.group_vid);
    player.token = ann.clone();
    let started = player.send("POST", "/playlist/player/sessions", body.clone()).await;
    assert_eq!(started.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(started.into_body(), usize::MAX).await.expect("body");
    let session: WebPlayerSessionDto = serde_json::from_slice(&bytes).expect("session");
    let address = format!("/playlist/player/sessions/{}", session.session_id);
    let beat = format!("{address}/heartbeat");

    player.token = reader;
    for (method, uri) in [("POST", "/playlist/player/sessions"), ("POST", beat.as_str()), ("DELETE", address.as_str())]
    {
        assert_eq!(player.send(method, uri, body.clone()).await.status(), StatusCode::FORBIDDEN, "{method} {uri}");
    }

    player.token = bob;
    assert_eq!(player.send("POST", &beat, String::new()).await.status(), StatusCode::NOT_FOUND);
    player.send("DELETE", &address, String::new()).await;
    player.token = ann;
    assert_eq!(player.send("POST", &beat, String::new()).await.status(), StatusCode::NO_CONTENT, "still running");
    assert_eq!(player.send("DELETE", &address, String::new()).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(player.send("POST", &beat, String::new()).await.status(), StatusCode::NOT_FOUND);

    let started = player.send("POST", "/playlist/player/sessions", body).await;
    let bytes = axum::body::to_bytes(started.into_body(), usize::MAX).await.expect("body");
    let session: WebPlayerSessionDto = serde_json::from_slice(&bytes).expect("session");
    assert_eq!(player.env.get(&session.url).await.status(), StatusCode::OK);
    player.env.app_state.auth.token_revocations.revoke_subject(&UserId::web("ann"), i64::MAX).await.expect("revoke");
    assert_eq!(player.env.get(&session.url).await.status(), StatusCode::FORBIDDEN, "the sign-in was revoked");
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

#[tokio::test]
async fn failover_group_picks_first_supported_member_and_reports_source() {
    let env =
        GroupPlaybackEnv::builder(&["solis", "xandar"]).hls().with_member_video_codecs(&[Some("hevc"), Some("h264")]);
    let player = PlayerEnv::new(env.build().await, 2, true);
    let xandar_vid = player.env.member_vid("xandar");

    let session = player.started(player.env.group_vid, None).await;
    assert!(session.url.ends_with(&format!("/{xandar_vid}.m3u8")), "url={}", session.url);
    assert_eq!(session.source, Some(xandar_vid));
    assert_eq!(session.title, "ZDF HD");
    assert_eq!(player.env.origin_hits("solis"), 0);
    assert_eq!(player.env.origin_hits("xandar"), 0);
    assert_eq!(player.beat(&session).await, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn failover_group_plays_as_such_until_it_failed_then_member_by_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "xandar"]).hls().with_member_video_codecs(&[None, Some("h264")]);
    let player = PlayerEnv::new(env.build().await, 2, true);
    let solis_vid = player.env.member_vid("solis");
    let xandar_vid = player.env.member_vid("xandar");

    let first = player.started(player.env.group_vid, None).await;
    assert!(first.url.ends_with(&format!("/{}.m3u8", player.env.group_vid)), "url={}", first.url);
    assert_eq!(first.source, Some(player.env.group_vid));

    let mut failed = vec![player.env.group_vid];
    let mut previous = first.session_id;
    for member_vid in [solis_vid, xandar_vid] {
        let (next, _) = player.started_with_failed_sources(player.env.group_vid, Some(&previous), &failed).await;
        assert!(next.url.ends_with(&format!("/{member_vid}.m3u8")), "url={}", next.url);
        assert_eq!(next.source, Some(member_vid));
        assert_eq!(next.title, "ZDF HD");
        failed.push(member_vid);
        previous = next.session_id;
    }
    assert_eq!(player.env.origin_hits("solis"), 0);
    assert_eq!(player.env.origin_hits("xandar"), 0);
}

#[tokio::test]
async fn failover_group_with_all_members_failed_returns_source_failed() {
    let env =
        GroupPlaybackEnv::builder(&["solis", "xandar"]).hls().with_member_video_codecs(&[Some("h264"), Some("h264")]);
    let player = PlayerEnv::new(env.build().await, 2, true);
    let solis_vid = player.env.member_vid("solis");
    let xandar_vid = player.env.member_vid("xandar");

    let response = player.start_with_failed_sources(player.env.group_vid, None, &[solis_vid, xandar_vid]).await;
    assert_eq!(refusal(response).await, (StatusCode::BAD_GATEWAY, WebPlayerRefusalDto::SourceFailed));

    // When only the first member failed and the remaining member is refused, its refusal is returned.
    let no_hls_client = r#"{"hls":false,"containers":["mp4"],"video":["h264"],"audio":["aac"]}"#;
    let body = serde_json::json!({
        "virtual_id": player.env.group_vid,
        "client": serde_json::from_str::<serde_json::Value>(no_hls_client).expect("client"),
        "failed_sources": [solis_vid],
    })
    .to_string();
    let refused = player.send("POST", "/api/v1/me/player/sessions", body).await;
    assert_eq!(refusal(refused).await, (StatusCode::UNPROCESSABLE_ENTITY, WebPlayerRefusalDto::UnsupportedContainer));

    let over_limit: Vec<u32> = (1..=65).collect();
    let invalid = player.start_with_failed_sources(player.env.group_vid, None, &over_limit).await;
    assert!(invalid.status().is_client_error(), "unexpected status {}", invalid.status());
}

#[tokio::test]
async fn direct_member_request_is_only_replaced_after_it_failed() {
    let env =
        GroupPlaybackEnv::builder(&["solis", "xandar"]).hls().with_member_video_codecs(&[Some("hevc"), Some("h264")]);
    let player = PlayerEnv::new(env.build().await, 2, true);
    let solis_vid = player.env.member_vid("solis");
    let xandar_vid = player.env.member_vid("xandar");

    let refused = refusal(player.start(solis_vid, None).await).await;
    assert_eq!(refused, (StatusCode::UNPROCESSABLE_ENTITY, WebPlayerRefusalDto::UnsupportedVideo));

    let chosen = player.started(xandar_vid, None).await;
    assert!(chosen.url.ends_with(&format!("/{xandar_vid}.m3u8")), "url={}", chosen.url);
    assert_eq!(chosen.source, Some(xandar_vid));

    let (next, _) = player.started_with_failed_sources(solis_vid, Some(&chosen.session_id), &[solis_vid]).await;
    assert_eq!(next.source, Some(xandar_vid));
}

#[tokio::test]
async fn session_sources_depend_on_source_switch_and_group_size() {
    let env = GroupPlaybackEnv::builder(&["solis", "xandar"]).hls();
    let player = PlayerEnv::new(env.build().await, 2, true);
    let solis_vid = player.env.member_vid("solis");
    let xandar_vid = player.env.member_vid("xandar");

    let (without_switch, without_json) = player.started_with_failed_sources(player.env.group_vid, None, &[]).await;
    assert_eq!(without_switch.sources, Vec::new());
    assert!(without_json.get("sources").is_none());

    player.update_viewer(|user| user.player_features.source_switch = true);
    let (with_switch, with_json) =
        player.started_with_failed_sources(player.env.group_vid, Some(&without_switch.session_id), &[]).await;
    assert_eq!(with_switch.sources.len(), 2);
    assert!(with_json.get("sources").is_some());
    let marked = |session: &WebPlayerSessionDto| {
        session.sources.iter().map(|source| (source.member_vid, source.current)).collect::<Vec<_>>()
    };
    // Nothing plays yet, so nobody knows which member the group will pick.
    assert_eq!(marked(&with_switch), [(solis_vid, false), (xandar_vid, false)]);
    let (member, _) = player.started_with_failed_sources(xandar_vid, Some(&with_switch.session_id), &[]).await;
    assert_eq!(marked(&member), [(solis_vid, false), (xandar_vid, true)]);
    assert_eq!(member.title, with_switch.title, "a member goes by the name of its group");

    let (plain, plain_json) =
        player.started_with_failed_sources(player.env.plain_vid, Some(&member.session_id), &[]).await;
    assert_eq!(plain.source, None);
    assert_eq!(plain.sources, Vec::new());
    assert!(plain_json.get("source").is_none());
    assert!(plain_json.get("sources").is_none());

    let single_env = GroupPlaybackEnv::builder(&["solis"]).hls();
    let single_player = PlayerEnv::new(single_env.build().await, 2, true);
    single_player.update_viewer(|user| user.player_features.source_switch = true);
    let (single, single_json) = single_player.started_with_failed_sources(single_player.env.group_vid, None, &[]).await;
    assert_eq!(single.source, Some(single_player.env.group_vid));
    assert_eq!(single.sources, Vec::new());
    assert!(single_json.get("sources").is_none());
}

#[tokio::test]
async fn hidden_group_returns_not_found_for_group_and_members() {
    let env =
        GroupPlaybackEnv::builder(&["solis", "xandar"]).hls().with_member_video_codecs(&[Some("h264"), Some("h264")]);
    let player = PlayerEnv::new(env.build().await, 2, true);
    let solis_vid = player.env.member_vid("solis");
    let xandar_vid = player.env.member_vid("xandar");

    let filter = Arc::new(shared::foundation::get_filter(r#"Group != "General""#, None).expect("valid filter"));
    player.update_viewer(|user| user.t_filter = Some(Arc::clone(&filter)));

    for vid in [player.env.group_vid, solis_vid, xandar_vid] {
        assert_eq!(
            refusal(player.start(vid, None).await).await,
            (StatusCode::NOT_FOUND, WebPlayerRefusalDto::NotFound)
        );
    }
}

/// `seconds` of video on `video_pid` with two clock values each second.
fn clocked_ts_for(video_pid: u16, seconds: u64) -> Vec<u8> {
    let clock = |half_seconds: u64| {
        let base = half_seconds * 45_000;
        let mut packet =
            vec![0x47, u8::try_from(video_pid >> 8).expect("pid"), u8::try_from(video_pid & 0xFF).expect("pid")];
        packet.extend([0x20, 183, 0x10]);
        packet.extend_from_slice(&u32::try_from(base >> 1).expect("short stream").to_be_bytes());
        packet.extend([0x7E, 0]);
        packet.resize(188, 0xFF);
        packet
    };
    (0..seconds)
        .flat_map(|second| [member_ts(video_pid, 4), clock(second * 2), clock(second * 2 + 1)])
        .collect::<Vec<_>>()
        .concat()
}

async fn wait_for_endlist(player: &PlayerEnv, url: &str) -> String {
    for _ in 0..150 {
        let response = player.env.get(url).await;
        assert_eq!(response.status(), StatusCode::OK);
        let text = GroupPlaybackEnv::response_text(response).await;
        if text.contains("#EXT-X-ENDLIST") {
            return text;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the playlist never ended");
}

#[tokio::test]
async fn fixed_member_transport_stream_failure_is_refused_and_group_still_fails_over() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .origin_status("korath", 503)
        .channel_unavailable_video()
        .with_member_video_codecs(&[Some("hevc"), Some("h264")]);
    let player = PlayerEnv::new(env.build().await, 2, true);
    let notices = &player.env.app_state.app_config.custom_stream_response;
    let mut videos = notices.load_full().expect("notice videos").as_ref().clone();
    videos.provider_connections_exhausted.clone_from(&videos.channel_unavailable);
    notices.store(Some(Arc::new(videos)));
    let korath_vid = player.env.member_vid("korath");
    let session = player.started(player.env.group_vid, None).await;
    assert_eq!(session.source, Some(korath_vid));
    assert!(session.fixed_source);
    assert!(session.url.ends_with(&format!("/{korath_vid}.m3u8")), "url={}", session.url);
    assert_eq!(
        refusal(player.env.get(&session.url).await).await,
        (StatusCode::BAD_GATEWAY, WebPlayerRefusalDto::SourceFailed)
    );
    assert_eq!((player.env.origin_hits("korath"), player.env.origin_hits("solis")), (1, 0));
    assert_eq!(player.stop(&session).await, StatusCode::NO_CONTENT);
    player.wait_for_free_slots().await;

    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .origin_status("solis", 503)
        .origin_mode("korath", FakeOriginMode::TsThenStall(clocked_ts(3)))
        .with_member_video_codecs(&[None, Some("h264")]);
    let player = PlayerEnv::new(env.build().await, 2, true);
    let session = player.started(player.env.group_vid, None).await;
    assert_eq!(session.source, Some(player.env.group_vid));
    assert!(!session.fixed_source);
    let playlist = GroupPlaybackEnv::response_text(player.env.get(&session.url).await).await;
    assert!(playlist.contains("seg-0.ts"), "{playlist}");
    assert_eq!((player.env.origin_hits("solis"), player.env.origin_hits("korath")), (1, 1));
    assert_eq!(player.stop(&session).await, StatusCode::NO_CONTENT);
    player.wait_for_free_slots().await;
}

#[tokio::test]
async fn fixed_member_hls_failure_is_refused_and_group_and_member_clients_still_fail_over() {
    let env = GroupPlaybackEnv::builder(&["solis", "xandar"])
        .hls()
        .origin_mode("xandar", FakeOriginMode::EmptyBody)
        .with_member_video_codecs(&[Some("hevc"), Some("h264")]);
    let player = PlayerEnv::new(env.build().await, 2, true);
    let xandar_vid = player.env.member_vid("xandar");
    let session = player.started(player.env.group_vid, None).await;
    assert_eq!(session.source, Some(xandar_vid));
    assert!(session.fixed_source);
    assert!(session.url.ends_with(&format!("/{xandar_vid}.m3u8")), "url={}", session.url);
    assert_eq!(
        refusal(player.env.get(&session.url).await).await,
        (StatusCode::BAD_GATEWAY, WebPlayerRefusalDto::SourceFailed)
    );
    assert_eq!((player.env.origin_hits("xandar"), player.env.origin_hits("solis")), (1, 0));
    assert_eq!(player.stop(&session).await, StatusCode::NO_CONTENT);
    player.wait_for_free_slots().await;

    let env = GroupPlaybackEnv::builder(&["solis", "xandar"])
        .hls()
        .origin_mode("solis", FakeOriginMode::EmptyBody)
        .with_member_video_codecs(&[None, Some("h264")]);
    let player = PlayerEnv::new(env.build().await, 2, true);
    let session = player.started(player.env.group_vid, None).await;
    assert_eq!(session.source, Some(player.env.group_vid));
    assert!(!session.fixed_source);
    let manifest = player.env.get(&session.url).await;
    assert_eq!(manifest.status(), StatusCode::OK);
    assert!(GroupPlaybackEnv::response_text(manifest).await.starts_with("#EXTM3U"));
    assert_eq!((player.env.origin_hits("solis"), player.env.origin_hits("xandar")), (1, 1));

    player.update_viewer(|user| user.proxy = ProxyType::Reverse(None));
    let solis_vid = player.env.member_vid("solis");
    assert_eq!(player.env.get_hls_manifest(solis_vid).await.status(), StatusCode::OK);
    assert_eq!((player.env.origin_hits("solis"), player.env.origin_hits("xandar")), (2, 2));
    assert_eq!(player.stop(&session).await, StatusCode::NO_CONTENT);
    player.wait_for_free_slots().await;
}

#[tokio::test]
async fn fixed_member_running_transport_stream_ends_without_switching() {
    const SOLIS_PID: u16 = 0x100;
    const KORATH_PID: u16 = 0x200;
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .channel_unavailable_video()
        .origin_mode("korath", FakeOriginMode::FixedBytes(clocked_ts_for(KORATH_PID, 9)))
        .origin_mode("solis", FakeOriginMode::TsStream(clocked_ts_for(SOLIS_PID, 9)))
        .with_member_video_codecs(&[Some("hevc"), Some("h264")]);
    let player = PlayerEnv::new(env.build().await, 2, true);
    let session = player.started(player.env.group_vid, None).await;
    assert_eq!(session.source, Some(player.env.member_vid("korath")));
    assert!(session.fixed_source);

    let playlist = GroupPlaybackEnv::response_text(player.env.get(&session.url).await).await;
    assert!(playlist.contains("seg-0.ts"), "{playlist}");
    let ended = wait_for_endlist(&player, &session.url).await;
    let base = session.url.rsplit_once('/').expect("path").0;
    for file in ended.lines().filter(|line| line.contains(".ts")) {
        let segment = player.env.get(&format!("{base}/{file}")).await;
        let data = axum::body::to_bytes(segment.into_body(), usize::MAX).await.expect("segment");
        assert!(has_pid(&data, KORATH_PID) && !has_pid(&data, SOLIS_PID), "no other member and no notice video");
    }
    assert_eq!((player.env.origin_hits("korath"), player.env.origin_hits("solis")), (1, 0));
    assert_eq!(player.stop(&session).await, StatusCode::NO_CONTENT);
    player.wait_for_free_slots().await;
}

#[tokio::test]
async fn shared_stream_switches_for_ordinary_viewer_and_ends_fixed_member_session() {
    const SOLIS_PID: u16 = 0x100;
    const KORATH_PID: u16 = 0x200;
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .share_ts()
        .with_qos("korath", 2, 95)
        .with_qos("solis", 1, 20)
        .origin_mode("korath", FakeOriginMode::TsThenStall(clocked_ts_for(KORATH_PID, 9)))
        .origin_mode("solis", FakeOriginMode::TsStream(clocked_ts_for(SOLIS_PID, 9)))
        .with_member_video_codecs(&[Some("hevc"), Some("h264")])
        .with_failover(FailoverGroupRuntimeConfig {
            no_data_timeout_secs: 3,
            max_outage_secs: 10,
            ..Default::default()
        });
    let player = PlayerEnv::new(env.build().await, 2, true);
    disable_burst(&player.env);

    let session = player.started(player.env.group_vid, None).await;
    assert_eq!(session.source, Some(player.env.member_vid("korath")));
    assert!(session.fixed_source);
    let playlist = GroupPlaybackEnv::response_text(player.env.get(&session.url).await).await;
    assert!(playlist.contains("seg-0.ts"), "{playlist}");
    assert_eq!(player.env.origin_hits("korath"), 1);

    player.update_viewer(|user| user.proxy = ProxyType::Reverse(None));
    let ordinary = player.env.get_xtream_live(player.env.group_vid).await;
    assert_eq!(ordinary.status(), StatusCode::OK);
    assert_eq!(player.env.origin_hits("korath"), 1, "the ordinary viewer joins the shared stream");
    let ordinary_read =
        tokio::spawn(read_body_until(ordinary, Duration::from_secs(15), |read| has_pid(read, SOLIS_PID)));

    let ended = wait_for_endlist(&player, &session.url).await;
    assert!(ended.contains("#EXT-X-ENDLIST"), "{ended}");
    let (body, stream_ended) = ordinary_read.await.expect("ordinary read");
    assert!(
        has_pid(&body, SOLIS_PID),
        "the ordinary viewer goes on with the next member: len={} ended={stream_ended} solis_hits={} korath_hits={}",
        body.len(),
        player.env.origin_hits("solis"),
        player.env.origin_hits("korath")
    );
    assert!(!stream_ended, "the ordinary viewer goes on with the next member");
    assert_eq!((player.env.origin_hits("korath"), player.env.origin_hits("solis")), (1, 1));
    assert_eq!(player.stop(&session).await, StatusCode::NO_CONTENT);
    player.wait_for_free_slots().await;
}

#[tokio::test]
async fn a_running_group_with_a_member_the_browser_cannot_play_is_joined_by_its_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .share_ts()
        .origin_mode("korath", FakeOriginMode::TsThenStall(clocked_ts_for(0x200, 9)))
        .with_qos("korath", 2, 95)
        .with_member_video_codecs(&[Some("hevc"), Some("h264")]);
    let player = PlayerEnv::new(env.build().await, 2, true);
    player.update_viewer(|user| user.proxy = ProxyType::Reverse(None));
    let ordinary = player.env.get_xtream_live(player.env.group_vid).await;
    assert_eq!(ordinary.status(), StatusCode::OK);
    assert_eq!(player.env.origin_hits("korath"), 1);

    let session = player.started(player.env.group_vid, None).await;
    assert_eq!(session.source, Some(player.env.member_vid("korath")));
    assert!(session.fixed_source, "the failover of the group could lead to the other member");
    drop(ordinary);
}

/// The media playlist of a cached HLS session once the server has one.
async fn cached_media_playlist(player: &PlayerEnv, variant: &str) -> String {
    for _ in 0..100 {
        let response = player.env.get(variant).await;
        if response.status() == StatusCode::OK {
            return GroupPlaybackEnv::response_text(response).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no media playlist at {variant}");
}

fn cached_hls_env() -> super::group_playback_support::GroupPlaybackEnvBuilder {
    GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .origin_mode("solis", FakeOriginMode::HlsAdvancing)
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .with_member_video_codecs(&[Some("h264"), Some("h264")])
}

#[tokio::test]
async fn a_fixed_member_gets_its_own_cached_session_next_to_the_group() {
    let player = PlayerEnv::new(cached_hls_env().build().await, 2, true);
    player.update_viewer(|user| user.proxy = ProxyType::Reverse(None));
    let ordinary = first_segment_url(&player.env.get_hls_manifest_text(player.env.group_vid).await);
    cached_media_playlist(&player, &ordinary).await;
    assert_eq!(player.env.origin_hits("korath"), 0);

    let session = player.started(player.env.member_vid("korath"), None).await;
    let master = GroupPlaybackEnv::response_text(player.env.get(&session.url).await).await;
    let own = player.env.get(&first_segment_url(&master)).await;
    assert_eq!(own.status(), StatusCode::OK, "{master}");
    assert!(player.env.origin_hits("korath") > 0);

    let key = tuliprox_hls::api::HlsSessionKey::for_group(player.env.target.id, player.env.group_vid);
    let group = player.env.app_state.hls.proxy.sessions().get_by_key(&key).await.expect("group session");
    assert_eq!(group.read().await.origin_source.input_name.as_ref(), "solis", "the others keep their member");
}

#[tokio::test]
async fn a_cached_session_goes_on_after_a_switch_by_hand() {
    let player = PlayerEnv::new(cached_hls_env().build().await, 2, true);
    player.update_viewer(|user| user.player_features.source_switch = true);
    let korath_vid = player.env.member_vid("korath");
    let session = player.started(player.env.member_vid("solis"), None).await;
    let master = GroupPlaybackEnv::response_text(player.env.get(&session.url).await).await;
    let variant = first_segment_url(&master);
    let segment = first_segment_url(&cached_media_playlist(&player, &variant).await);
    assert_eq!(player.env.get(&segment).await.status(), StatusCode::OK);

    let streams = player.env.app_state.active_users.active_streams().await;
    let uid = streams.first().expect("a stream").uid;
    let uri = format!("/api/v1/me/streams/{uid}/failover-switch");
    let switched = player.send("POST", &uri, format!(r#"{{"member_vid":{korath_vid}}}"#)).await;
    assert_eq!(switched.status(), StatusCode::OK);
    let playlist = cached_media_playlist(&player, &variant).await;
    assert!(playlist.lines().any(|line| line == "#EXT-X-DISCONTINUITY"), "{playlist}");
}

#[tokio::test]
async fn an_administrator_plays_a_target_with_an_hls_cache() {
    let env = GroupPlaybackEnv::builder(&["solis"]).hls_cache().origin_mode("solis", FakeOriginMode::HlsAdvancing);
    let mut player = PlayerEnv::new(env.build().await, 2, false);
    let app_state = Arc::clone(&player.env.app_state);
    player.router = v1_api_playlist_register_with_permissions(axum::Router::new(), &app_state).with_state(app_state);
    player.token = {
        let config = player.env.app_state.app_config.config.load();
        let auth = config.web_ui.as_ref().and_then(|ui| ui.auth.as_ref()).expect("auth");
        crate::auth::create_jwt_web_user(auth, "ann", Permission::PlaylistRead.into(), 0, UserId::from("web:ann"))
            .expect("token")
    };
    let body =
        format!(r#"{{"target_id":{},"virtual_id":{},"client":{CLIENT}}}"#, player.env.target.id, player.env.group_vid);
    let started = player.send("POST", "/playlist/player/sessions", body).await;
    let session: WebPlayerSessionDto =
        serde_json::from_str(&GroupPlaybackEnv::response_text(started).await).expect("session");
    let master = GroupPlaybackEnv::response_text(player.env.get(&session.url).await).await;
    let playlist = cached_media_playlist(&player, &first_segment_url(&master)).await;
    assert_eq!(player.env.get(&first_segment_url(&playlist)).await.status(), StatusCode::OK, "{playlist}");
}

#[tokio::test]
async fn stored_codecs_skip_a_group_member_but_not_one_picked_by_hand() {
    let env = GroupPlaybackEnv::builder(&["solis", "xandar"]).hls();
    let player = PlayerEnv::new(env.build().await, 2, true);
    let solis_vid = player.env.member_vid("solis");
    let xandar_vid = player.env.member_vid("xandar");
    let now = u64::try_from(chrono::Utc::now().timestamp()).expect("timestamp");
    tuliprox_repository::store_stream_codecs(
        &player.env.app_state.app_config,
        "solis",
        "1",
        vec!["hevc".to_string()],
        vec!["aac".to_string()],
        now,
    )
    .await;

    let group = player.started(player.env.group_vid, None).await;
    assert_eq!(group.source, Some(xandar_vid), "the stored hevc member is skipped");
    assert!(group.url.ends_with(&format!("/{xandar_vid}.m3u8")), "url={}", group.url);

    let picked = player.started(solis_vid, Some(&group.session_id)).await;
    assert_eq!(picked.source, Some(solis_vid), "a member picked by hand is always tried");
    assert!(picked.url.ends_with(&format!("/{solis_vid}.m3u8")), "url={}", picked.url);
}

#[tokio::test]
async fn avoid_sources_skip_a_group_member_without_counting_as_failed() {
    let env = GroupPlaybackEnv::builder(&["solis", "xandar"]).hls();
    let player = PlayerEnv::new(env.build().await, 2, true);
    let solis_vid = player.env.member_vid("solis");
    let xandar_vid = player.env.member_vid("xandar");

    let avoided = player.started_with_avoid_sources(player.env.group_vid, None, &[solis_vid]).await;
    assert_eq!(avoided.source, Some(xandar_vid));

    // With every member avoided a new start still plans again without them, like a first start.
    let replanned = player
        .started_with_avoid_sources(player.env.group_vid, Some(&avoided.session_id), &[solis_vid, xandar_vid])
        .await;
    assert_eq!(replanned.source, Some(player.env.group_vid));
    assert!(replanned.url.ends_with(&format!("/{}.m3u8", player.env.group_vid)), "url={}", replanned.url);
}

#[tokio::test]
async fn the_codecs_of_a_cut_stream_are_remembered_for_the_next_start() {
    let env = GroupPlaybackEnv::builder(&["solis", "xandar"])
        .share_ts()
        .origin_mode("solis", FakeOriginMode::TsThenStall(clocked_ts(9)));
    let player = PlayerEnv::new(env.build().await, 1, true);

    let session = player.started(player.env.group_vid, None).await;
    assert_eq!(session.source, Some(player.env.group_vid), "the group plays as such");
    let playlist = player.env.get(&session.url).await;
    assert_eq!(playlist.status(), StatusCode::OK);

    let app_config = Arc::clone(&player.env.app_state.app_config);
    let mut remembered = None;
    for _ in 0..100 {
        let now = u64::try_from(chrono::Utc::now().timestamp()).expect("timestamp");
        let found = tuliprox_repository::load_stream_codecs(&app_config, "solis", &["1".to_string()], now).await;
        if let Some(entry) = found.get("1") {
            remembered = Some((entry.video.clone(), entry.audio.clone()));
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(remembered, Some((vec!["h264".to_string()], Vec::new())), "the cut stream told its codecs once");
    assert_eq!(player.stop(&session).await, StatusCode::NO_CONTENT);
    player.wait_for_free_slots().await;
}
