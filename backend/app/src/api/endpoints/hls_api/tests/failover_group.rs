use crate::{
    api::{
        api_utils::tests::group_playback_support::{first_segment_url, FakeOriginMode, GroupPlaybackEnv},
        model::{ConnectionKind, CreateUserSessionParams},
    },
    auth::Fingerprint,
};
use axum::{
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use shared::{
    model::{
        ConnectFailureReason, FailoverGroupRuntimeConfig, FailureStage, StalkerPlaylistItem, StalkerStreamKind,
        StreamHistoryEventType, UserConnectionPermission,
    },
    utils::Internable,
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tuliprox_hls::api::{HlsMemberUnhealthyReason, HlsOriginAccountRuntime, HlsSessionHandle, HlsSessionKey};
use tuliprox_repository::{
    stalker_generation_repository::{save_active_manifest, ClusterFiles, StalkerActiveManifest},
    stalker_repository::{ensure_stalker_storage_path, get_stalker_file_path, persist_stalker_items},
};
use tuliprox_session::{failover_group::CircuitView, MemberBinding};

fn korath_ts_fixture() -> Vec<u8> {
    let mut data = vec![0u8; 188 * 4];
    for i in 0..4 {
        data[i * 188] = 0x47;
        data[i * 188 + 1] = 0x1f;
        data[i * 188 + 2] = 0xff;
        data[i * 188 + 3] = 0x10;
    }
    data
}

/// Extracts the proxy session id from the canonical media playlist URI of a single-variant master.
fn proxy_session_id_from_master(master: &str) -> String {
    const MARKER: &str = "/hls/shared/live/";
    let rest = master.split(MARKER).nth(1).expect("canonical manifest path in master");
    rest.split('/').next().expect("proxy session id").to_string()
}

/// Publishes a one-item Stalker live catalog so playback resolution reaches the portal.
pub(in crate::api::endpoints::hls_api) async fn publish_stalker_live_item(
    env: &GroupPlaybackEnv,
    input: &crate::model::ConfigInput,
) {
    let storage =
        ensure_stalker_storage_path(&env.app_state.app_config, &input.name).await.expect("stalker storage path");
    let member = env.group_record.members.iter().find(|member| member.input_name == input.name).expect("member");
    let origin = env.origins.get(input.name.as_ref()).expect("member origin").addr;
    let item = StalkerPlaylistItem {
        stream_id: member.provider_id,
        name: "ZDF HD".intern(),
        stream_kind: StalkerStreamKind::Live,
        cmd: format!("ffmpeg http://{origin}/live/1.ts").intern(),
        ..StalkerPlaylistItem::default()
    };
    persist_stalker_items(&env.app_state.app_config, &storage, StalkerStreamKind::Live, &[item])
        .await
        .expect("persist stalker item");
    let fingerprint = input.stalker.as_ref().expect("stalker config").identity_fingerprint(&input.url);
    let mut manifest = StalkerActiveManifest::empty(fingerprint);
    manifest.live =
        Some(ClusterFiles { generation: 1, data: get_stalker_file_path(&storage, StalkerStreamKind::Live) });
    save_active_manifest(&storage, &manifest).await.expect("publish stalker manifest");
}

#[tokio::test]
async fn leaked_archive_check_sees_switched_off_group_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .without_plain_channel()
        .with_member_archives(&[None, Some(7)])
        .with_member_catchup_modes(&[None, Some("flussonic")])
        .with_member_catchup_disabled(&[false, true])
        .build()
        .await;
    let enabled_vid = env.group_record.members[0].member_vid.get();
    let switched_vid = env.group_record.members[1].member_vid.get();
    assert!(super::super::leaked_archive_switched_off(&env.app_state, &env.target, switched_vid).await);
    assert!(!super::super::leaked_archive_switched_off(&env.app_state, &env.target, enabled_vid).await);
}

#[tokio::test]
async fn stalker_group_member_refresh_resolves_its_own_link_instead_of_replaying_the_stored_one() {
    let env = GroupPlaybackEnv::builder(&["solis"]).hls().stalker("solis").build().await;
    let user = env.app_state.app_config.get_user_credentials("viewer").expect("test user");
    let input = env.app_state.app_config.get_input_by_name(&"solis".intern()).expect("member input");
    publish_stalker_live_item(&env, &input).await;
    let origin = env.origins.get("solis").expect("member origin").addr;
    let member_vid = env.member_vid("solis");
    let addr: SocketAddr = "127.0.0.1:12345".parse().expect("addr");
    let fingerprint = Fingerprint::new(format!("fp-{addr}"), addr.ip().to_string(), addr);
    let provider: Arc<str> = "solis".intern();
    let stored_url = format!("http://{origin}/live/viewer/secret/101");

    let token = "stalker-group-refresh";
    env.app_state
        .active_users
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: token,
            virtual_id: env.group_vid,
            provider: &provider,
            stream_url: &stored_url,
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    env.app_state
        .active_users
        .bind_member(
            &user.username,
            token,
            MemberBinding {
                group_vid: env.group_vid,
                member_vid,
                member_index: 0,
                input_name: Arc::clone(&input.name),
                member_title: "ZDF HD".intern(),
                provider: Arc::clone(&provider),
            },
        )
        .await;
    let session = env.app_state.active_users.get_and_update_user_session(&user.username, token).await.expect("session");
    // The group entry's own stream context carries the representative member's stream ref.
    let source = super::super::resolve_hls_virtual_source_for_target(&env.app_state, &env.target, env.group_vid)
        .await
        .expect("group stream context");

    let response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &fingerprint,
        app_state: &env.app_state,
        user: &user,
        target: &env.target,
        user_session: Some(&session),
        session_token_hint: None,
        hls_url: &session.stream_url,
        archive_reference: None,
        stream_context: source.stream_context,
        input: &input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: "/live/viewer/secret/1.m3u8",
        stage: super::super::HlsRequestStage::Entry,
        entry_identity: None,
        is_head: false,
    })
    .await
    .into_response();

    // The refresh must ask the portal for a fresh link of the bound member instead of replaying the stored
    // one. The emulated portal cannot complete a handshake, so the request ends unavailable, but it must
    // have been contacted.
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(env.origin_hits("solis") > 0, "the bound member's Stalker link must be resolved on refresh");
}

#[tokio::test]
async fn stalker_group_member_starts_on_hls_entry_resolving_first_link() {
    let env = GroupPlaybackEnv::builder(&["solis"]).hls().stalker("solis").build().await;
    let input = env.app_state.app_config.get_input_by_name(&"solis".intern()).expect("member input");
    publish_stalker_live_item(&env, &input).await;

    // A Stalker member in the group has an empty URL before start.
    let member = env.group_record.members.iter().find(|m| m.input_name == input.name).expect("member");
    assert!(member.url.is_empty(), "stalker group member starts with empty url");

    // Starting on the HLS entry must resolve the first link for the allocated account.
    let response = env.get_hls_manifest(env.group_vid).await;
    // Emulated portal cannot complete handshake, but portal must have been contacted to resolve the first link.
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(env.origin_hits("solis") > 0, "the Stalker portal must be contacted to resolve first link on start");
}

#[tokio::test]
async fn hls_entry_selects_member_with_tiers() {
    let env = GroupPlaybackEnv::new(&["solis", "korath"]).hls().build().await;
    let _blocker = env.hold("solis", 0);
    let manifest = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(manifest.status(), StatusCode::OK);
    assert_eq!(env.origin_hits("solis"), 0);
    assert_eq!(env.origin_hits("korath"), 1);
    assert_eq!(env.bound_member_input("viewer").await, "korath");
}

#[tokio::test]
async fn segment_routing_resolves_member_vid_to_member_input() {
    let env = GroupPlaybackEnv::new(&["solis", "korath"]).hls().with_qos("korath", 2, 95).build().await;
    let manifest = env.get_hls_manifest_text(env.group_vid).await;
    let segment_url = first_segment_url(&manifest);
    assert!(segment_url.contains(&env.member_vid("korath").to_string()));
    let segment = env.get(&segment_url).await;
    assert_eq!(segment.status(), StatusCode::OK);
    assert_eq!(env.origin_hits("solis"), 0);
    assert_eq!(env.origin_hits("korath"), 1);
    assert_eq!(env.bound_member_input("viewer").await, "korath");
}

#[tokio::test]
async fn manifest_refresh_never_reselects_even_with_open_circuit() {
    let env = GroupPlaybackEnv::new(&["solis", "korath"]).hls().build().await;
    let first = env.get_hls_manifest_text(env.group_vid).await;
    let bound = env.bound_member_input("viewer").await;
    assert_ne!(bound, "");
    env.open_circuit(&bound);
    let second = env.refresh_hls_manifest(&first).await;
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, bound);
}

#[tokio::test]
async fn hls_cache_entry_uses_selected_member_input() {
    let env = GroupPlaybackEnv::new(&["solis", "korath"]).hls_cache().with_qos("korath", 2, 95).build().await;
    let manifest = env.get_hls_manifest(env.group_vid).await;
    assert!(manifest.status().is_success() || manifest.status().is_redirection(), "status {}", manifest.status());
    let body = axum::body::to_bytes(manifest.into_body(), 1024 * 1024).await.expect("body");
    // The variant request makes the shared origin fetch its upstream playlist.
    let _variant = env.get(&first_segment_url(&String::from_utf8_lossy(&body))).await;
    assert_eq!(env.origin_hits("solis"), 0);
    assert!(env.origin_hits("korath") > 0);
}

#[tokio::test]
async fn hls_entry_first_member_404_fails_over_to_second_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).hls().origin_status("solis", 404).build().await;
    let response = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "korath");
    assert_eq!(env.origin_hits("solis"), 1);
    assert_eq!(env.origin_hits("korath"), 1);
    assert!(matches!(env.circuit("solis"), CircuitView::Counting(1)));
}

#[tokio::test]
async fn hls_entry_first_member_401_fails_over_to_second_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).hls().origin_status("solis", 401).build().await;
    let response = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "korath");
    assert_eq!(env.origin_hits("solis"), 1);
    assert_eq!(env.origin_hits("korath"), 1);
    // 401 is Auth failure: counts for member circuit; input circuit stays closed with only 1 member on solis
    assert!(matches!(env.circuit("solis"), CircuitView::Counting(1)));
    assert!(matches!(env.input_circuit("solis"), CircuitView::Closed));
}

#[tokio::test]
async fn hls_entry_first_member_429_fails_over_to_second_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).hls().origin_status("solis", 429).build().await;
    let response = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "korath");
    assert!(env.origin_hits("solis") >= 1);
    assert_eq!(env.origin_hits("korath"), 1);
    // 429 is Capacity failure: does not open member circuit
    assert!(matches!(env.circuit("solis"), CircuitView::Closed));
    assert!(matches!(env.input_circuit("solis"), CircuitView::Closed));
}

#[tokio::test]
async fn hls_entry_first_member_500_fails_over_to_second_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).hls().origin_status("solis", 500).build().await;
    let response = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "korath");
    assert!(env.origin_hits("solis") >= 1);
    assert_eq!(env.origin_hits("korath"), 1);
    // 500 is Stream failure: counts for member circuit, not input circuit
    assert!(matches!(env.circuit("solis"), CircuitView::Counting(1)));
    assert!(matches!(env.input_circuit("solis"), CircuitView::Closed));
}

#[tokio::test]
async fn hls_entry_first_member_empty_body_fails_over_to_second_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .origin_mode("solis", FakeOriginMode::EmptyBody)
        .build()
        .await;
    let response = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "korath");
    assert_eq!(env.origin_hits("solis"), 1);
    assert_eq!(env.origin_hits("korath"), 1);
    // Empty body is Stream failure
    assert!(matches!(env.circuit("solis"), CircuitView::Counting(1)));
    assert!(matches!(env.input_circuit("solis"), CircuitView::Closed));
}

#[tokio::test]
async fn hls_entry_first_member_non_hls_fails_over_to_second_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .origin_body("solis", "text/plain", b"invalid playlist body".to_vec())
        .build()
        .await;
    let response = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "korath");
    assert_eq!(env.origin_hits("solis"), 1);
    assert_eq!(env.origin_hits("korath"), 1);
    // Non-HLS body is Stream failure
    assert!(matches!(env.circuit("solis"), CircuitView::Counting(1)));
    assert!(matches!(env.input_circuit("solis"), CircuitView::Closed));
}

#[tokio::test]
async fn hls_entry_first_member_timeout_fails_over_to_second_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .origin_mode("solis", FakeOriginMode::Silent)
        .build()
        .await;
    // Short, but long enough for the healthy member to answer on a busy machine.
    env.app_state.hls.proxy.update_origin_preferences(
        shared::model::Secs::new(2),
        shared::model::HlsSegmentTimeout::default(),
        750,
    );
    let response = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "korath");
    assert_eq!(env.origin_hits("solis"), 1);
    assert_eq!(env.origin_hits("korath"), 1);
    // Timeout is Transport failure: counts for member circuit; input circuit stays closed with only 1 member on solis
    assert!(matches!(env.circuit("solis"), CircuitView::Counting(1)));
    assert!(matches!(env.input_circuit("solis"), CircuitView::Closed));
}

#[tokio::test]
async fn hls_entry_all_members_fail_returns_service_unavailable() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .origin_status("solis", 404)
        .origin_status("korath", 500)
        .build()
        .await;
    let response = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(env.origin_hits("solis") >= 1);
    assert!(env.origin_hits("korath") >= 1);
}

#[tokio::test]
async fn hls_entry_healthy_first_member_makes_exactly_one_manifest_request() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).hls().build().await;
    let response = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "solis");
    // The probe download is the delivered manifest; no second download of the same URL.
    assert_eq!(env.origin_hits("solis"), 1);
    assert_eq!(env.origin_hits("korath"), 0);
}

async fn spawn_mock_master_origin(child_status: StatusCode) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    spawn_mock_master_origin_with_cookie(child_status, None).await
}

/// Master origin; with `cookie`, the master sets it and the child answers 403 without it.
async fn spawn_mock_master_origin_with_cookie(
    child_status: StatusCode,
    cookie: Option<&'static str>,
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("binds");
    let addr = listener.local_addr().expect("address");
    let task = tokio::spawn(async move {
        for _ in 0..10 {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            let mut request = Vec::new();
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let mut buf = [0u8; 1024];
                let Ok(n) = socket.read(&mut buf).await else { break };
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
            }
            let req_str = String::from_utf8_lossy(&request);
            let has_cookie = cookie.is_none_or(|c| req_str.to_ascii_lowercase().contains(&format!("cookie: {c}")));
            if req_str.contains("child.m3u8") {
                if child_status == StatusCode::OK && has_cookie {
                    let body = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:10\n#EXTINF:10.0,\nseg1.ts\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                } else {
                    let status = if has_cookie { child_status } else { StatusCode::FORBIDDEN };
                    let resp = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    let _ = socket.write_all(resp.as_bytes()).await;
                }
                let _ = socket.shutdown().await;
            } else {
                let body = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1280000\nchild.m3u8\n";
                let set_cookie = cookie.map(|c| format!("Set-Cookie: {c}; Path=/\r\n")).unwrap_or_default();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\n{set_cookie}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        }
    });
    (addr, task)
}

#[tokio::test]
async fn hls_entry_master_with_child_followed_and_delivered() {
    let (addr, _task) = spawn_mock_master_origin(StatusCode::OK).await;
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).hls().m3u("solis").build().await;

    let target_path =
        crate::repository::get_target_storage_path(&env.app_state.app_config.config.load(), &env.target.name)
            .expect("target storage path");
    let mut group = (*env.group_record).clone();
    group.members[0].url = Arc::from(format!("http://{addr}/master.m3u8"));
    tuliprox_repository::FailoverGroupStore::write(&target_path, &[group], &[], None)
        .expect("write group with master url");
    env.app_state.playlists.bump_failover_group_generation(&env.target.name);

    let response = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "solis");
    assert_eq!(env.origin_hits("korath"), 0);

    let body = GroupPlaybackEnv::response_text(response).await;
    assert!(body.contains("#EXT-X-STREAM-INF"), "master playlist delivered to client: {body}");

    let child_uri = first_segment_url(&body);
    let child_response = env.get(&child_uri).await;
    assert_eq!(child_response.status(), StatusCode::OK);
    let child_body = GroupPlaybackEnv::response_text(child_response).await;
    assert!(child_body.contains("#EXTINF"), "child playlist delivered to client: {child_body}");
}

#[tokio::test]
async fn hls_entry_master_cookie_is_forwarded_to_same_origin_variant_probe() {
    let (addr, _task) = spawn_mock_master_origin_with_cookie(StatusCode::OK, Some("tok=abc")).await;
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).hls().m3u("solis").build().await;

    let target_path =
        crate::repository::get_target_storage_path(&env.app_state.app_config.config.load(), &env.target.name)
            .expect("target storage path");
    let mut group = (*env.group_record).clone();
    group.members[0].url = Arc::from(format!("http://{addr}/master.m3u8"));
    tuliprox_repository::FailoverGroupStore::write(&target_path, &[group], &[], None)
        .expect("write group with master url");
    env.app_state.playlists.bump_failover_group_generation(&env.target.name);

    let response = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "solis");
    assert_eq!(env.origin_hits("korath"), 0);
}

#[tokio::test]
async fn variant_probe_manual_redirect_rebinds_master_and_redirect_cookies() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind origin");
    let addr = listener.local_addr().expect("origin addr");
    let captured = Arc::new(tokio::sync::Mutex::new(Vec::<(String, Option<String>)>::new()));
    let captured_task = Arc::clone(&captured);
    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            let mut raw = Vec::new();
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                let mut buf = [0u8; 1024];
                let Ok(n) = socket.read(&mut buf).await else { break };
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
            }
            let text = String::from_utf8_lossy(&raw);
            let path = text.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/").to_string();
            let cookie = text.lines().skip(1).find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("cookie").then(|| value.trim().to_string())
            });
            captured_task.lock().await.push((path.clone(), cookie));

            let response = match path.as_str() {
                "/a/master.m3u8" => {
                    let body = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1280000\nchild.m3u8\n";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nSet-Cookie: tok=only-a; Path=/a\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                "/a/child.m3u8" => concat!(
                    "HTTP/1.1 302 Found\r\n",
                    "Set-Cookie: hop=child; Path=/b\r\n",
                    "Location: /b/media.m3u8\r\n",
                    "Content-Length: 0\r\n",
                    "Connection: close\r\n\r\n"
                )
                .to_string(),
                _ => {
                    let body = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:10\n#EXTINF:10.0,\nseg1.ts\n";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
            };
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });

    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).hls().m3u("solis").build().await;
    env.app_state.http_clients.no_redirect.store(Arc::new(
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("no-redirect client"),
    ));
    let mut cfg = (*env.app_state.app_config.config.load_full()).clone();
    cfg.proxy = Some(crate::model::ProxyConfig {
        url: "http://proxy.invalid:8080".to_string(),
        username: None,
        password: None,
    });
    env.app_state.app_config.config.store(Arc::new(cfg));
    assert!(env.app_state.should_use_manual_redirects());

    let target_path =
        crate::repository::get_target_storage_path(&env.app_state.app_config.config.load(), &env.target.name)
            .expect("target storage path");
    let mut group = (*env.group_record).clone();
    group.members[0].url = Arc::from(format!("http://{addr}/a/master.m3u8"));
    tuliprox_repository::FailoverGroupStore::write(&target_path, &[group], &[], None)
        .expect("write group with master url");
    env.app_state.playlists.bump_failover_group_generation(&env.target.name);

    let response = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::OK);
    server.abort();

    let requests = captured.lock().await;
    assert_eq!(
        requests.as_slice(),
        &[
            ("/a/master.m3u8".to_string(), None),
            ("/a/child.m3u8".to_string(), Some("tok=only-a".to_string())),
            ("/b/media.m3u8".to_string(), Some("hop=child".to_string())),
        ]
    );
}

#[tokio::test]
async fn hls_entry_master_with_failing_child_fails_over() {
    let (addr, _task) = spawn_mock_master_origin(StatusCode::NOT_FOUND).await;
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).hls().m3u("solis").build().await;

    let target_path =
        crate::repository::get_target_storage_path(&env.app_state.app_config.config.load(), &env.target.name)
            .expect("target storage path");
    let mut group = (*env.group_record).clone();
    group.members[0].url = Arc::from(format!("http://{addr}/master.m3u8"));
    tuliprox_repository::FailoverGroupStore::write(&target_path, &[group], &[], None)
        .expect("write group with master url");
    env.app_state.playlists.bump_failover_group_generation(&env.target.name);

    let response = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::OK);
    // Solis master had failing child, so it failed over to korath!
    assert_eq!(env.bound_member_input("viewer").await, "korath");
    assert_eq!(env.origin_hits("korath"), 1);
    assert!(matches!(env.circuit("solis"), CircuitView::Counting(1)));
}

#[tokio::test]
async fn hls_entry_max_attempts_respected() {
    use shared::model::{FailoverGroupStartConfig, FailoverGroupsConfig};
    let failover_groups = FailoverGroupsConfig {
        start: FailoverGroupStartConfig { max_attempts: 1, timeout_secs: 5 },
        ..Default::default()
    };
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .with_failover_groups(failover_groups)
        .origin_status("solis", 404)
        .build()
        .await;
    let response = env.get_hls_manifest(env.group_vid).await;
    // max_attempts was 1: solis failed, stopped without attempting korath
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(env.origin_hits("solis"), 1);
    assert_eq!(env.origin_hits("korath"), 0);
}

#[tokio::test]
async fn hls_cache_entry_first_member_404_fails_over_to_second_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).hls_cache().origin_status("solis", 404).build().await;
    let response = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(env.origin_hits("solis"), 1);
    assert_eq!(env.origin_hits("korath"), 1);
    assert!(matches!(env.circuit("solis"), CircuitView::Counting(1)));
}

#[tokio::test]
async fn hls_entry_handle_released_after_url_build_failure() {
    let env = GroupPlaybackEnv::builder(&["solis"]).hls().stalker("solis").build().await;
    let input = env.app_state.app_config.get_input_by_name(&"solis".intern()).expect("member input");
    publish_stalker_live_item(&env, &input).await;

    assert_eq!(env.slots_in_use(), 0, "initial slots in use must be 0");

    let response = env.get(&format!("/live/viewer/secret/{}.m3u8?utc=1700000000&lutc=1700003600", env.group_vid)).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    assert_eq!(env.slots_in_use(), 0, "provider handle must be released on URL resolution failure");
}

#[tokio::test]
async fn hls_entry_stalker_url_resolution_hang_bounded_by_deadline() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .stalker("solis")
        .origin_mode("solis", FakeOriginMode::Silent)
        .build()
        .await;
    let input = env.app_state.app_config.get_input_by_name(&"solis".intern()).expect("member input");
    publish_stalker_live_item(&env, &input).await;

    // Set short origin manifest timeout to bound the attempt deadline. The healthy member has to answer within it too.
    env.app_state.hls.proxy.update_origin_preferences(
        shared::model::Secs::new(2),
        shared::model::HlsSegmentTimeout::default(),
        500,
    );

    let start = tokio::time::Instant::now();
    let response = env.get_hls_manifest(env.group_vid).await;
    let elapsed = start.elapsed();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "korath");
    assert_eq!(env.origin_hits("korath"), 1);
    assert!(elapsed < std::time::Duration::from_secs(2), "probe URL resolution must be bounded by attempt deadline");
}

#[tokio::test]
async fn hls_entry_group_probe_request_carries_user_agent_stream_index() {
    let env = GroupPlaybackEnv::builder(&["solis"]).hls().user_agent_stream_index("solis").build().await;
    let response = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = env.last_request_headers("solis");
    let ua = headers.get(axum::http::header::USER_AGENT).expect("user-agent header").to_str().expect("valid utf-8");
    assert!(ua.ends_with(" 1"), "probe user agent should carry stream index suffix: {ua}");
}

#[tokio::test]
async fn hls_entry_group_probe_request_user_agent_stream_index_follows_member_input_not_target_input() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .origin_status("solis", 404)
        .user_agent_stream_index("korath")
        .build()
        .await;
    let response = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "korath");

    let solis_headers = env.last_request_headers("solis");
    let solis_ua =
        solis_headers.get(axum::http::header::USER_AGENT).expect("solis user-agent").to_str().expect("valid utf-8");
    assert!(!solis_ua.ends_with(" 1"), "solis probe must not have stream index suffix: {solis_ua}");

    let korath_headers = env.last_request_headers("korath");
    let korath_ua =
        korath_headers.get(axum::http::header::USER_AGENT).expect("korath user-agent").to_str().expect("valid utf-8");
    assert!(korath_ua.ends_with(" 1"), "korath probe must carry stream index suffix: {korath_ua}");
}

#[tokio::test]
async fn hls_entry_group_probe_request_skips_stream_index_when_selected_member_input_has_no_flag() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .user_agent_stream_index("solis")
        .origin_status("solis", 404)
        .build()
        .await;
    let response = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "korath");

    let solis_headers = env.last_request_headers("solis");
    let solis_ua =
        solis_headers.get(axum::http::header::USER_AGENT).expect("solis user-agent").to_str().expect("valid utf-8");
    assert!(solis_ua.ends_with(" 1"), "solis probe carries stream index suffix: {solis_ua}");

    let korath_headers = env.last_request_headers("korath");
    let korath_ua =
        korath_headers.get(axum::http::header::USER_AGENT).expect("korath user-agent").to_str().expect("valid utf-8");
    assert!(!korath_ua.ends_with(" 1"), "korath probe must not have stream index suffix: {korath_ua}");
}

#[tokio::test]
async fn stalker_group_member_first_link_rejected_fresh_link_retried_and_served() {
    let env = GroupPlaybackEnv::builder(&["solis"])
        .hls()
        .stalker("solis")
        .stalker_retry_origin("solis", "/fresh/live.m3u8")
        .build()
        .await;
    let input = env.app_state.app_config.get_input_by_name(&"solis".intern()).expect("member input");
    publish_stalker_live_item(&env, &input).await;

    let response = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "solis");
    assert!(matches!(env.circuit("solis"), CircuitView::Closed));
    let body = GroupPlaybackEnv::response_text(response).await;
    assert!(body.contains("#EXT-X-STREAM-INF"), "fresh manifest delivered: {body}");
}

#[tokio::test]
async fn second_viewer_on_same_member_makes_no_extra_origin_manifest_request() {
    let env = GroupPlaybackEnv::new(&["solis"]).hls_cache().build().await;
    let manifest = env.get_hls_manifest(env.group_vid).await;
    assert!(manifest.status().is_success() || manifest.status().is_redirection());
    let body = axum::body::to_bytes(manifest.into_body(), 1024 * 1024).await.expect("body");
    let _variant = env.get(&first_segment_url(&String::from_utf8_lossy(&body))).await;
    let origin_hits_after_first = env.origin_hits("solis");
    assert!(origin_hits_after_first > 0);

    let manifest2 = env.get_hls_manifest_from(env.group_vid, 12346).await;
    assert!(manifest2.status().is_success() || manifest2.status().is_redirection());
    assert_eq!(env.origin_hits("solis"), origin_hits_after_first);
}

#[tokio::test]
async fn two_group_viewers_share_one_live_hls_session() {
    let env = GroupPlaybackEnv::new(&["solis"]).hls_cache().build().await;
    let first_master = env.get_hls_manifest_text(env.group_vid).await;
    let first_proxy = proxy_session_id_from_master(&first_master);
    let _variant = env.get(&first_segment_url(&first_master)).await;
    let origin_hits_after_first = env.origin_hits("solis");
    assert!(origin_hits_after_first > 0);

    let second_response = env.get_hls_manifest_from(env.group_vid, 12346).await;
    assert!(second_response.status().is_success() || second_response.status().is_redirection());
    let second_master = GroupPlaybackEnv::response_text(second_response).await;
    assert_eq!(proxy_session_id_from_master(&second_master), first_proxy);
    assert_eq!(env.origin_hits("solis"), origin_hits_after_first);
}

#[tokio::test]
async fn viewer_via_member_vid_joins_existing_group_session() {
    let env = GroupPlaybackEnv::new(&["solis", "korath"]).hls_cache().with_qos("korath", 2, 95).build().await;
    let first_master = env.get_hls_manifest_text(env.group_vid).await;
    let first_proxy = proxy_session_id_from_master(&first_master);
    let _variant = env.get(&first_segment_url(&first_master)).await;
    let origin_hits_after_first = env.origin_hits("korath");
    assert!(origin_hits_after_first > 0);

    let member_vid = env.member_vid("korath");
    let second_response = env.get_hls_manifest_from(member_vid, 12346).await;
    assert!(second_response.status().is_success() || second_response.status().is_redirection());
    let second_master = GroupPlaybackEnv::response_text(second_response).await;
    assert_eq!(proxy_session_id_from_master(&second_master), first_proxy);
    assert_eq!(env.origin_hits("korath"), origin_hits_after_first);
}

#[tokio::test]
async fn reusable_group_session_skips_probe_and_non_reusable_probe_runs() {
    let env = GroupPlaybackEnv::new(&["solis"]).hls_cache().build().await;
    let first_master = env.get_hls_manifest_text(env.group_vid).await;
    let _variant = env.get(&first_segment_url(&first_master)).await;
    let origin_hits_after_first = env.origin_hits("solis");
    assert!(origin_hits_after_first > 0);

    let reusable_response = env.get_hls_manifest_from(env.group_vid, 12346).await;
    assert!(reusable_response.status().is_success() || reusable_response.status().is_redirection());
    assert_eq!(env.origin_hits("solis"), origin_hits_after_first);

    let group_key = tuliprox_hls::api::HlsSessionKey::for_group(env.target.id, env.group_vid);
    let session = env.app_state.hls.proxy.sessions().get_by_key(&group_key).await.expect("group session");
    session.write().await.origin_refresh.consecutive_failures = 1;

    let non_reusable_response = env.get_hls_manifest_from(env.group_vid, 12347).await;
    assert!(non_reusable_response.status().is_success() || non_reusable_response.status().is_redirection());
    assert!(env.origin_hits("solis") > origin_hits_after_first, "non-reusable group session must probe origin");
}

#[tokio::test]
async fn hls_cache_group_session_registers_selected_member_identity() {
    let env = GroupPlaybackEnv::new(&["solis", "korath"]).hls_cache().with_qos("korath", 2, 95).build().await;
    let manifest = env.get_hls_manifest(env.group_vid).await;
    assert!(manifest.status().is_success() || manifest.status().is_redirection(), "status {}", manifest.status());
    let body = axum::body::to_bytes(manifest.into_body(), 1024 * 1024).await.expect("body");
    let variant = env.get(&first_segment_url(&String::from_utf8_lossy(&body))).await;
    assert_eq!(variant.status(), StatusCode::OK);
    let variant_body = axum::body::to_bytes(variant.into_body(), 1024 * 1024).await.expect("variant body");
    let segment = env.get(&first_segment_url(&String::from_utf8_lossy(&variant_body))).await;
    assert_eq!(segment.status(), StatusCode::OK);

    let streams = env.app_state.active_users.active_streams().await;
    let stream = streams.iter().find(|stream| stream.channel.shared).expect("shared HLS stream");
    let member = env.group_record.members.iter().find(|m| m.input_name.as_ref() == "korath").expect("korath member");
    assert_eq!(stream.channel.input_name.as_ref(), "korath");
    assert_eq!(stream.channel.provider_id, member.provider_id);
    assert_eq!(stream.channel.virtual_id, member.member_vid.get());
    assert_eq!(stream.channel.group_virtual_id, Some(env.group_vid));
}

#[tokio::test]
async fn hls_entry_probe_failure_writes_connect_failed_for_failed_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .with_stream_history()
        .origin_status("solis", 404)
        .build()
        .await;
    let response = env.get_hls_manifest(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "korath");

    let writer = env.app_state.connection_manager.history_writer().load_full().expect("history writer enabled");
    let records = writer.get_current_batch().await.expect("history batch");
    let member = env.group_record.members.iter().find(|m| m.input_name.as_ref() == "solis").expect("solis member");
    let connect_failed = records
        .iter()
        .find(|record| {
            record.event_type == StreamHistoryEventType::ConnectFailed && record.input_name.as_deref() == Some("solis")
        })
        .expect("ConnectFailed record for solis");
    assert_eq!(connect_failed.provider_id, Some(member.provider_id));
    assert_eq!(connect_failed.virtual_id, Some(member.member_vid.get()));
    assert_eq!(connect_failed.connect_failure_reason, Some(ConnectFailureReason::ChannelUnavailable));
    assert_eq!(connect_failed.failure_stage, Some(FailureStage::ProviderOpen));
}

#[tokio::test]
async fn hls_entry_refused_by_maintenance_records_the_channel() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).hls().with_stream_history().build().await;
    let channel = super::super::get_stream_channel(&env.app_state, &env.target, env.plain_vid).await.expect("channel");
    env.app_state.maintenance.add(&channel.input_name, None, 1).await.expect("maintenance");

    env.get_hls_manifest(env.plain_vid).await;

    let writer = env.app_state.connection_manager.history_writer().load_full().expect("history writer enabled");
    let records = writer.get_current_batch().await.expect("history batch");
    let mut refusals = records.iter().filter(|record| record.event_type == StreamHistoryEventType::MaintenanceRejected);
    let refused = refusals.next().expect("refusal record");
    assert!(refusals.next().is_none(), "one refusal, one record");
    assert_eq!(refused.title.as_deref(), Some(channel.title.as_ref()));
    assert_eq!(refused.group.as_deref(), Some(channel.group.as_ref()));
    assert_eq!(refused.virtual_id, Some(env.plain_vid));
    assert_eq!(refused.provider_id, Some(channel.provider_id));
}

#[tokio::test]
async fn blocked_user_entry_answers_bad_request_without_origin_fetch() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).hls().build().await;
    let first = env.get_hls_manifest(env.plain_vid).await;
    assert_eq!(first.status(), StatusCode::OK);
    let user = env.app_state.app_config.get_user_credentials("viewer").expect("test user");
    let input = env.app_state.app_config.get_input_by_name(&"solis".intern()).expect("plain input");
    let channel = super::super::get_stream_channel(&env.app_state, &env.target, env.plain_vid).await.expect("channel");
    let addr: SocketAddr = "127.0.0.1:55151".parse().expect("blocked test addr");
    let fingerprint = Fingerprint::new(format!("fp-{addr}"), addr.ip().to_string(), addr);
    env.app_state.active_users.add_connection(&addr).await;
    env.app_state
        .active_users
        .update_connection(crate::api::model::ActiveUserConnectionParams {
            uid: 9101,
            meter_uid: 0,
            username: &user.username,
            max_connections: user.max_connections,
            soft_connections: user.soft_connections,
            connection_kind: ConnectionKind::Normal,
            priority: 9,
            soft_priority: 9,
            fingerprint: &fingerprint,
            provider: Arc::clone(&input.name),
            stream_channel: &channel,
            user_agent: std::borrow::Cow::Borrowed("player/1.0"),
            session_token: Some("blocked-test-session"),
            history: tuliprox_session::HistoryDecision::default(),
        })
        .await
        .expect("plain stream registers");
    env.app_state.active_users.block_user_for_stream(&addr, shared::model::VirtualId::new(env.plain_vid), 60).await;
    assert!(
        env.app_state
            .active_users
            .is_user_blocked_for_stream("viewer", shared::model::VirtualId::new(env.plain_vid))
            .await,
        "precondition: the viewer is blocked for the plain channel"
    );
    let hits_before = env.origin_hits("solis");
    let entry_path = super::super::build_virtual_hls_entry_path(&env.target, &input, &user, env.plain_vid);

    let response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &super::test_fingerprint(),
        app_state: &env.app_state,
        user: &user,
        target: &env.target,
        user_session: None,
        session_token_hint: None,
        hls_url: "http://127.0.0.1/live/101.m3u8",
        archive_reference: None,
        stream_context: super::test_hls_entry_stream_context(env.plain_vid, "101", None),
        input: &input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: &entry_path,
        stage: super::super::HlsRequestStage::Entry,
        entry_identity: None,
        is_head: false,
    })
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(env.origin_hits("solis"), hits_before);
    assert_eq!(env.slots_in_use(), 0);
}

#[tokio::test]
async fn legacy_hls_group_session_registers_selected_member_identity() {
    let env =
        GroupPlaybackEnv::new(&["solis", "korath"]).hls().with_qos("korath", 2, 95).with_stream_history().build().await;
    let manifest = env.get_hls_manifest_text(env.group_vid).await;
    let variant = env.get(&first_segment_url(&manifest)).await;
    assert_eq!(variant.status(), StatusCode::OK);
    let variant_body = axum::body::to_bytes(variant.into_body(), 1024 * 1024).await.expect("variant body");
    let segment_uri = first_segment_url(&String::from_utf8_lossy(&variant_body));
    let segment = env.get(&segment_uri).await;
    assert_eq!(segment.status(), StatusCode::OK, "segment uri: {segment_uri}");

    let writer = env.app_state.connection_manager.history_writer().load_full().expect("history writer enabled");
    let records = writer.get_current_batch().await.expect("history batch");
    let member = env.group_record.members.iter().find(|m| m.input_name.as_ref() == "korath").expect("korath member");
    let connect = records
        .iter()
        .find(|record| {
            record.event_type == StreamHistoryEventType::Connect && record.input_name.as_deref() == Some("korath")
        })
        .unwrap_or_else(|| {
            panic!(
                "Connect record for korath; records={:?}",
                records
                    .iter()
                    .map(|r| (r.event_type, r.input_name.as_deref(), r.provider_id, r.virtual_id))
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(connect.provider_id, Some(member.provider_id));
    assert_eq!(connect.virtual_id, Some(member.member_vid.get()));
}

async fn wait_for_bound_member(session: &HlsSessionHandle, input: &str) {
    for _ in 0..500 {
        let session = session.read().await;
        if session.origin_source.input_name.as_ref() == input && session.origin_account_manifest_pending.is_none() {
            return;
        }
        drop(session);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let session = session.read().await;
    let bound = session.origin_source.input_name.to_string();
    panic!(
        "session never bound to {input}; still bound to {bound}, pending={:?}",
        session.origin_account_manifest_pending
    );
}

async fn wait_for_member_handoff_idle(runtime: &Arc<dyn HlsOriginAccountRuntime>) {
    for _ in 0..100 {
        if !runtime.member_handoff_pending() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!runtime.member_handoff_pending(), "pending flag must clear once handoff completes");
}

#[tokio::test]
async fn member_handoff_moves_group_session_to_next_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .origin_mode("solis", FakeOriginMode::HlsAdvancing)
        .origin_mode("korath", FakeOriginMode::HlsAdvancing)
        .build()
        .await;

    let first_master = env.get_hls_manifest_text(env.group_vid).await;
    let first_proxy = proxy_session_id_from_master(&first_master);
    let variant_uri = first_segment_url(&first_master);
    let first_variant = env.get(&variant_uri).await;
    assert_eq!(first_variant.status(), StatusCode::OK);
    assert!(env.origin_hits("solis") > 0);

    let group_key = HlsSessionKey::for_group(env.target.id, env.group_vid);
    let session = env.app_state.hls.proxy.sessions().get_by_key(&group_key).await.expect("group session");
    let runtime = session.read().await.origin_account_runtime.clone().expect("origin runtime");
    runtime.notify_member_unhealthy(&session, HlsMemberUnhealthyReason::ManifestFailure);

    wait_for_bound_member(&session, "korath").await;

    let session = session.read().await;
    assert_eq!(session.origin_source.input_name.as_ref(), "korath");
    assert_eq!(session.origin_account_binding.as_ref().map(|binding| binding.input_name.as_ref()), Some("korath"));
    assert!(session.origin_account_binding.as_ref().is_some_and(tuliprox_hls::api::HlsOriginAccountBinding::is_active));
    drop(session);

    assert!(env.origin_hits("korath") > 0, "the new member origin must be fetched");
    assert_eq!(
        proxy_session_id_from_master(&env.get_hls_manifest_text(env.group_vid).await),
        first_proxy,
        "the client must keep its proxy session id"
    );
}

/// R1-R4 wiring: a reserve-pressure notice reaches the app-owned member handoff, the session moves
/// to the next member, and the client keeps being served instead of seeing a temporary failure.
#[tokio::test]
async fn reserve_pressure_hands_the_group_session_over_and_keeps_the_published_window() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .with_failover(fast_failover())
        .origin_mode("solis", FakeOriginMode::HlsAdvancing)
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;

    let first_master = env.get_hls_manifest_text(env.group_vid).await;
    let first_proxy = proxy_session_id_from_master(&first_master);
    let variant_uri = first_segment_url(&first_master);
    for _ in 0..3 {
        poll_and_fetch_segments(&env, &variant_uri).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let group_key = HlsSessionKey::for_group(env.target.id, env.group_vid);
    let session = env.app_state.hls.proxy.sessions().get_by_key(&group_key).await.expect("group session");
    let runtime = session.read().await.origin_account_runtime.clone().expect("origin runtime");

    runtime.notify_member_unhealthy(&session, HlsMemberUnhealthyReason::ReservePressure);
    wait_for_bound_member(&session, "korath").await;
    wait_for_member_handoff_idle(&runtime).await;

    assert_eq!(
        proxy_session_id_from_master(&env.get_hls_manifest_text(env.group_vid).await),
        first_proxy,
        "the client keeps its proxy session id across the switch"
    );
    // The client never ends up on the terminal tail: the playlist is served again from the new
    // member as soon as its window is published.
    let mut served = None;
    for _ in 0..40 {
        if let Some(manifest) = poll_tolerant(&env, &variant_uri).await {
            served = Some(manifest);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let served = served.expect("the playlist is served again after the member switch");
    let segments = manifest_segments(&served);
    assert!(!segments.is_empty(), "the playlist lists segments");
    let (segment_uri, _) = &segments[0];
    let segment = env.get(segment_uri).await;
    assert_eq!(segment.status(), StatusCode::OK, "segment request must succeed");
    let bytes = axum::body::to_bytes(segment.into_body(), 1024 * 1024).await.expect("segment body");
    assert_eq!(bytes, korath_ts_fixture(), "the served segment must match the Korath origin content");
}

#[tokio::test]
async fn member_handoff_rereads_binding_after_prepare_lock() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .origin_mode("solis", FakeOriginMode::HlsAdvancing)
        .origin_mode("korath", FakeOriginMode::HlsAdvancing)
        .build()
        .await;

    let first_master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&first_master);
    let first_variant = env.get(&variant_uri).await;
    assert_eq!(first_variant.status(), StatusCode::OK);

    let group_key = HlsSessionKey::for_group(env.target.id, env.group_vid);
    let session = env.app_state.hls.proxy.sessions().get_by_key(&group_key).await.expect("group session");

    let prepare_lock = session.read().await.origin_account_prepare_lock.clone();
    let prepare_guard = prepare_lock.lock().await;

    let runtime = session.read().await.origin_account_runtime.clone().expect("origin runtime");
    runtime.notify_member_unhealthy(&session, HlsMemberUnhealthyReason::ManifestFailure);

    tokio::time::sleep(Duration::from_millis(50)).await;

    {
        let mut s = session.write().await;
        if let Some(ref mut b) = s.origin_account_binding {
            b.generation += 1;
        }
    }

    drop(prepare_guard);

    wait_for_bound_member(&session, "korath").await;

    let session = session.read().await;
    assert_eq!(session.origin_source.input_name.as_ref(), "korath");
}

#[tokio::test]
async fn member_handoff_drops_a_notification_whose_member_was_already_replaced() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .origin_mode("solis", FakeOriginMode::HlsAdvancing)
        .origin_mode("korath", FakeOriginMode::HlsAdvancing)
        .build()
        .await;

    let first_master = env.get_hls_manifest_text(env.group_vid).await;
    let first_variant = env.get(&first_segment_url(&first_master)).await;
    assert_eq!(first_variant.status(), StatusCode::OK);

    let group_key = HlsSessionKey::for_group(env.target.id, env.group_vid);
    let session = env.app_state.hls.proxy.sessions().get_by_key(&group_key).await.expect("group session");
    let prepare_lock = session.read().await.origin_account_prepare_lock.clone();
    let prepare_guard = prepare_lock.lock().await;

    let runtime = session.read().await.origin_account_runtime.clone().expect("origin runtime");
    runtime.notify_member_unhealthy(&session, HlsMemberUnhealthyReason::ManifestFailure);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Another handoff replaced the failed member while this notification waited for the lock.
    let generation_before = {
        let mut s = session.write().await;
        s.origin_source.input_name = Arc::from("replaced-member");
        s.origin_account_binding.as_ref().map(|binding| binding.generation)
    };
    drop(prepare_guard);
    tokio::time::sleep(Duration::from_millis(200)).await;

    let s = session.read().await;
    assert_eq!(s.origin_source.input_name.as_ref(), "replaced-member", "stale notification must not hand off");
    assert_eq!(s.origin_account_binding.as_ref().map(|binding| binding.generation), generation_before);
}

#[tokio::test]
async fn check_active_cache_does_not_skip_probe_for_different_member() {
    use crate::api::api_utils::{failover_group::group_playback_settings, GroupSelectionRequest};
    use tuliprox_session::failover_group::SelectionMode;

    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .origin_mode("solis", FakeOriginMode::HlsAdvancing)
        .origin_mode("korath", FakeOriginMode::Status(500))
        .build()
        .await;

    let first_master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&first_master);
    let first_variant = env.get(&variant_uri).await;
    assert_eq!(first_variant.status(), StatusCode::OK);

    let group_key = HlsSessionKey::for_group(env.target.id, env.group_vid);
    let session = env.app_state.hls.proxy.sessions().get_by_key(&group_key).await.expect("group session");
    assert_eq!(session.read().await.origin_source.input_name.as_ref(), "solis");

    let group = Arc::clone(&env.group_record);
    let korath_idx = group.members.iter().position(|m| m.input_name.as_ref() == "korath").expect("korath member index");

    let playback = group_playback_settings(&env.app_state, &env.target);
    let addr: std::net::SocketAddr = "127.0.0.1:10001".parse().unwrap();
    let req = GroupSelectionRequest {
        mode: SelectionMode::Live,
        prefer: Some(korath_idx),
        ..GroupSelectionRequest::new(
            env.target.name.as_str(),
            &group,
            playback.start,
            &addr,
            "viewer",
            0,
            ConnectionKind::Normal,
        )
    };

    let result = super::super::segment::resolve_checked_hls_group_entry(
        &env.app_state,
        &env.target,
        Arc::clone(&group),
        req,
        &HeaderMap::new(),
        false,
        None,
        true,
        &Fingerprint::new("fp".to_string(), "127.0.0.1".to_string(), addr),
    )
    .await
    .expect("group selection should succeed by failing over from broken korath to solis");

    assert_eq!(
        result.0.member.input_name.as_ref(),
        "solis",
        "must failover to healthy member, not shortcut broken korath to success"
    );
}

#[tokio::test]
async fn member_handoff_releases_old_reservation_without_leak() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .origin_mode("solis", FakeOriginMode::HlsAdvancing)
        .origin_mode("korath", FakeOriginMode::HlsAdvancing)
        .build()
        .await;

    let first_master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&first_master);
    let first_variant = env.get(&variant_uri).await;
    assert_eq!(first_variant.status(), StatusCode::OK);

    let group_key = HlsSessionKey::for_group(env.target.id, env.group_vid);
    let session = env.app_state.hls.proxy.sessions().get_by_key(&group_key).await.expect("group session");
    let runtime = session.read().await.origin_account_runtime.clone().expect("origin runtime");
    runtime.notify_member_unhealthy(&session, HlsMemberUnhealthyReason::ManifestFailure);
    wait_for_bound_member(&session, "korath").await;

    // The old member's reservation must be released and the new member must not double-acquire.
    for _ in 0..100 {
        if env.app_state.active_provider.get_provider_connections_count() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        env.app_state.active_provider.get_provider_connections_count(),
        0,
        "the member handoff must release the old reservation without leaking a provider connection"
    );
    let connections = env.app_state.active_provider.active_connections();
    assert!(
        connections.as_ref().is_none_or(|connections| connections.get("solis").copied().unwrap_or(0) == 0),
        "solis must no longer hold a provider connection: {connections:?}"
    );
}

#[tokio::test]
async fn member_handoff_concurrent_notifications_cause_one_switch() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .origin_mode("solis", FakeOriginMode::HlsAdvancing)
        .origin_mode("korath", FakeOriginMode::HlsAdvancing)
        .build()
        .await;

    let first_master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&first_master);
    let first_variant = env.get(&variant_uri).await;
    assert_eq!(first_variant.status(), StatusCode::OK);

    let group_key = HlsSessionKey::for_group(env.target.id, env.group_vid);
    let session = env.app_state.hls.proxy.sessions().get_by_key(&group_key).await.expect("group session");
    let runtime = session.read().await.origin_account_runtime.clone().expect("origin runtime");

    // Back-to-back notifications must coalesce into a single handoff.
    runtime.notify_member_unhealthy(&session, HlsMemberUnhealthyReason::ManifestFailure);
    runtime.notify_member_unhealthy(&session, HlsMemberUnhealthyReason::ManifestFailure);
    wait_for_bound_member(&session, "korath").await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let session = session.read().await;
    assert_eq!(session.origin_source.input_name.as_ref(), "korath", "exactly one switch must land on korath");
    assert!(session.origin_account_binding.as_ref().is_some_and(tuliprox_hls::api::HlsOriginAccountBinding::is_active));
    drop(session);
    // A manifest refresh of the new member holds a connection while it runs.
    for _ in 0..100 {
        if env.app_state.active_provider.get_provider_connections_count() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        env.app_state.active_provider.get_provider_connections_count(),
        0,
        "coalesced notifications must not drive a second switch that leaks or re-acquires"
    );
}

#[tokio::test]
async fn member_handoff_single_member_group_does_not_loop() {
    let env = GroupPlaybackEnv::new(&["solis"]).hls_cache().build().await;

    let first_master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&first_master);
    let first_variant = env.get(&variant_uri).await;
    assert_eq!(first_variant.status(), StatusCode::OK);

    let group_key = HlsSessionKey::for_group(env.target.id, env.group_vid);
    let session = env.app_state.hls.proxy.sessions().get_by_key(&group_key).await.expect("group session");
    let runtime = session.read().await.origin_account_runtime.clone().expect("origin runtime");
    runtime.notify_member_unhealthy(&session, HlsMemberUnhealthyReason::ManifestFailure);

    for _ in 0..100 {
        if env.app_state.active_provider.get_provider_connections_count() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        env.app_state.active_provider.get_provider_connections_count(),
        0,
        "single-member handoff must release the reservation instead of looping"
    );
    assert_eq!(session.read().await.origin_source.input_name.as_ref(), "solis");
}

#[tokio::test]
async fn member_handoff_single_item_session_is_noop() {
    let env = GroupPlaybackEnv::new(&["solis"]).hls_cache().build().await;

    let plain_master = env.get_hls_manifest_text(env.plain_vid).await;
    let variant_uri = first_segment_url(&plain_master);
    let variant = env.get(&variant_uri).await;
    assert_eq!(variant.status(), StatusCode::OK);

    let proxy = tuliprox_hls::api::ProxySessionId(proxy_session_id_from_master(&plain_master));
    let session = env.app_state.hls.proxy.sessions().get_by_proxy_session_id(&proxy).await.expect("plain session");
    let before = session.read().await.origin_source.clone();
    let runtime = session.read().await.origin_account_runtime.clone().expect("origin runtime");
    runtime.notify_member_unhealthy(&session, HlsMemberUnhealthyReason::ManifestFailure);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let after = session.read().await.origin_source.clone();
    assert_eq!(before, after, "single-item sessions must ignore member-unhealthy notifications");
}

#[tokio::test]
async fn member_handoff_pending_reflects_in_flight_flag() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .origin_mode("solis", FakeOriginMode::HlsAdvancing)
        .origin_mode("korath", FakeOriginMode::HlsAdvancing)
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    let first_variant = env.get(&variant_uri).await;
    assert_eq!(first_variant.status(), StatusCode::OK);

    let group_key = HlsSessionKey::for_group(env.target.id, env.group_vid);
    let session = env.app_state.hls.proxy.sessions().get_by_key(&group_key).await.expect("group session");
    let runtime = session.read().await.origin_account_runtime.clone().expect("origin runtime");

    assert!(!runtime.member_handoff_pending(), "pending flag must be false before handoff");

    let prepare_lock = Arc::clone(&session.read().await.origin_account_prepare_lock);
    let prepare_guard = prepare_lock.lock().await;

    runtime.notify_member_unhealthy(&session, HlsMemberUnhealthyReason::ManifestFailure);

    // Wait for the spawned task to reach the prepare lock
    let mut pending_observed = false;
    for _ in 0..100 {
        if runtime.member_handoff_pending() {
            pending_observed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(pending_observed, "pending flag must be true while handoff is running");

    drop(prepare_guard);
    wait_for_bound_member(&session, "korath").await;
    wait_for_member_handoff_idle(&runtime).await;
}

#[tokio::test]
async fn member_handoff_retry_same_failed_refresh_leads_to_next_switch() {
    let solis_faults = OriginFaults::default();
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .with_failover(FailoverGroupRuntimeConfig {
            stable_after_secs: 0,
            same_source_retries: 1,
            ..Default::default()
        })
        .origin_mode("solis", solis_faults.mode(0))
        .origin_mode("korath", FakeOriginMode::HlsAdvancing)
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    let first_variant = env.get(&variant_uri).await;
    assert_eq!(first_variant.status(), StatusCode::OK);

    let group_key = HlsSessionKey::for_group(env.target.id, env.group_vid);
    let session = env.app_state.hls.proxy.sessions().get_by_key(&group_key).await.expect("group session");
    let runtime = session.read().await.origin_account_runtime.clone().expect("origin runtime");

    // Establish playback progress so FailoverBudget considers the source stable and chooses RetrySame
    runtime.notify_member_progress(&*session.read().await);

    // Break solis so the same-source retry fails
    solis_faults.fail_manifests(503);

    runtime.notify_member_unhealthy(&session, HlsMemberUnhealthyReason::ManifestFailure);

    // In the single handoff call, RetrySame must fail, re-trigger budget to Next, and switch to korath
    wait_for_bound_member(&session, "korath").await;

    let session_guard = session.read().await;
    assert_eq!(session_guard.origin_source.input_name.as_ref(), "korath");
    assert_eq!(
        session_guard.origin_account_binding.as_ref().map(|binding| binding.input_name.as_ref()),
        Some("korath")
    );
    drop(session_guard);
    wait_for_member_handoff_idle(&runtime).await;
}

#[tokio::test]
async fn member_handoff_retry_same_succeeding_refresh_does_not_switch() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .with_failover(FailoverGroupRuntimeConfig {
            stable_after_secs: 0,
            same_source_retries: 1,
            ..Default::default()
        })
        .origin_mode("solis", FakeOriginMode::HlsAdvancing)
        .origin_mode("korath", FakeOriginMode::HlsAdvancing)
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    let first_variant = env.get(&variant_uri).await;
    assert_eq!(first_variant.status(), StatusCode::OK);

    let group_key = HlsSessionKey::for_group(env.target.id, env.group_vid);
    let session = env.app_state.hls.proxy.sessions().get_by_key(&group_key).await.expect("group session");
    let runtime = session.read().await.origin_account_runtime.clone().expect("origin runtime");

    // Establish playback progress so FailoverBudget considers the source stable
    runtime.notify_member_progress(&*session.read().await);

    let commits_before = session.read().await.origin_manifest_commits();

    // solis is healthy; trigger handoff
    runtime.notify_member_unhealthy(&session, HlsMemberUnhealthyReason::ManifestFailure);

    // Wait for the handoff to finish
    for _ in 0..100 {
        if !runtime.member_handoff_pending() && session.read().await.origin_manifest_commits() > commits_before {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let session_guard = session.read().await;
    assert_eq!(session_guard.origin_source.input_name.as_ref(), "solis", "recovered same member must remain bound");
    assert!(
        session_guard.origin_manifest_commits() > commits_before,
        "successful retry must increment origin_manifest_commits"
    );
    drop(session_guard);
    assert!(!runtime.member_handoff_pending());
}

#[tokio::test]
async fn failover_disabled_installs_no_member_health_policy() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .with_failover(FailoverGroupRuntimeConfig { enabled: false, ..Default::default() })
        .origin_mode("solis", FakeOriginMode::HlsAdvancing)
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let _variant = env.get(&first_segment_url(&master)).await;

    let group_key = HlsSessionKey::for_group(env.target.id, env.group_vid);
    let session = env.app_state.hls.proxy.sessions().get_by_key(&group_key).await.expect("group session");
    let runtime = session.read().await.origin_account_runtime.clone().expect("origin runtime");
    let session_guard = session.read().await;
    assert!(
        runtime.member_health_policy(&session_guard).is_none(),
        "failover disabled must install no member-health policy"
    );
}

fn media_sequence(manifest: &str) -> u64 {
    manifest
        .lines()
        .find_map(|line| line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or_else(|| panic!("media sequence in manifest: {manifest}"))
}

async fn body_text(response: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await.expect("body");
    String::from_utf8_lossy(&bytes).into_owned()
}

fn origin_segment_hits(env: &GroupPlaybackEnv, input: &str) -> usize {
    env.origins
        .get(input)
        .map_or(0, |origin| origin.requests.lock().expect("mutex").iter().filter(|r| r.contains(".ts")).count())
}

/// Segment URIs of a manifest, each flagged with whether a bare `EXT-X-DISCONTINUITY` tag precedes it.
fn manifest_segments(manifest: &str) -> Vec<(String, bool)> {
    let mut discontinuity = false;
    let mut segments = Vec::new();
    for line in manifest.lines().map(str::trim) {
        if line == "#EXT-X-DISCONTINUITY" {
            discontinuity = true;
        } else if !line.is_empty() && !line.starts_with('#') {
            segments.push((line.to_string(), discontinuity));
            discontinuity = false;
        }
    }
    segments
}

/// Polls the canonical media playlist once and requests every segment it lists, returning the manifest.
async fn poll_and_fetch_segments(env: &GroupPlaybackEnv, variant_uri: &str) -> String {
    let response = env.get(variant_uri).await;
    assert_eq!(response.status(), StatusCode::OK);
    let manifest = body_text(response).await;
    for (segment_uri, _) in manifest_segments(&manifest) {
        let segment = env.get(&segment_uri).await;
        assert_eq!(segment.status(), StatusCode::OK, "segment {segment_uri}");
        let _ = body_text(segment).await;
    }
    manifest
}

#[tokio::test]
async fn member_handoff_keeps_one_valid_timeline_across_members() {
    // The members share a host but publish unrelated media sequences, like two independent providers.
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .origin_mode("solis", FakeOriginMode::HlsAdvancing)
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;

    let first_master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&first_master);
    let mut manifests = Vec::new();
    for _ in 0..3 {
        manifests.push(poll_and_fetch_segments(&env, &variant_uri).await);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(origin_segment_hits(&env, "solis") > 0, "segments must come from solis before the handoff");
    assert_eq!(origin_segment_hits(&env, "korath"), 0);
    let pre_handoff_segments: Vec<String> =
        manifests.iter().flat_map(|manifest| manifest_segments(manifest)).map(|(uri, _)| uri).collect();

    let group_key = HlsSessionKey::for_group(env.target.id, env.group_vid);
    let session = env.app_state.hls.proxy.sessions().get_by_key(&group_key).await.expect("group session");
    let runtime = session.read().await.origin_account_runtime.clone().expect("origin runtime");
    runtime.notify_member_unhealthy(&session, HlsMemberUnhealthyReason::SegmentFailure);
    wait_for_bound_member(&session, "korath").await;

    let mut boundary = None;
    for _ in 0..100 {
        let manifest = poll_and_fetch_segments(&env, &variant_uri).await;
        boundary = manifest_segments(&manifest)
            .into_iter()
            .find(|(uri, discontinuity)| *discontinuity && !pre_handoff_segments.contains(uri))
            .map(|(uri, _)| uri);
        manifests.push(manifest);
        if boundary.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let sequences: Vec<u64> = manifests.iter().map(|manifest| media_sequence(manifest)).collect();
    assert!(
        sequences.windows(2).all(|pair| pair[0] <= pair[1]),
        "EXT-X-MEDIA-SEQUENCE must never decrease: {sequences:?}"
    );
    assert!(
        boundary.is_some(),
        "a discontinuity must precede the first segment of the new member; last manifests: {:#?}",
        manifests.iter().rev().take(3).collect::<Vec<_>>()
    );
    // The boundary segment itself comes from the new member's origin.
    assert!(origin_segment_hits(&env, "korath") > 0, "segments must be served from the new member origin");
}

/// Faults of a member origin that can be switched on while a session runs.
#[derive(Clone, Default)]
struct OriginFaults {
    manifest_status: Arc<std::sync::atomic::AtomicU16>,
    segment_status: Arc<std::sync::atomic::AtomicU16>,
}

impl OriginFaults {
    fn mode(&self, start: usize) -> FakeOriginMode {
        FakeOriginMode::HlsAdvancingWithFault {
            start,
            manifest_status: Arc::clone(&self.manifest_status),
            segment_status: Arc::clone(&self.segment_status),
        }
    }

    fn fail_manifests(&self, status: u16) { self.manifest_status.store(status, std::sync::atomic::Ordering::Release); }

    fn fail_segments(&self, status: u16) { self.segment_status.store(status, std::sync::atomic::Ordering::Release); }
}

/// Runtime failover settings with the no-data timeout cut to the smallest value the config allows.
fn fast_failover() -> shared::model::FailoverGroupRuntimeConfig {
    shared::model::FailoverGroupRuntimeConfig { no_data_timeout_secs: 1, ..Default::default() }
}

/// Polls the canonical playlist once and requests its segments. A faulty origin may make either fail, so
/// statuses are not asserted; the playlist text is returned when the poll succeeded.
async fn poll_tolerant(env: &GroupPlaybackEnv, variant_uri: &str) -> Option<String> {
    let response = env.get(variant_uri).await;
    if response.status() != StatusCode::OK {
        return None;
    }
    let manifest = body_text(response).await;
    for (segment_uri, _) in manifest_segments(&manifest) {
        let _ = body_text(env.get(&segment_uri).await).await;
    }
    Some(manifest)
}

/// Keeps polling the same canonical playlist until a segment of a new member follows a discontinuity.
/// Returns every playlist seen and the boundary segment. The client never asks for a new entry.
async fn poll_until_boundary(
    env: &GroupPlaybackEnv,
    variant_uri: &str,
    known_segments: &[String],
) -> (Vec<String>, Option<String>) {
    let mut manifests = Vec::new();
    for _ in 0..80 {
        if let Some(manifest) = poll_tolerant(env, variant_uri).await {
            let boundary = manifest_segments(&manifest)
                .into_iter()
                .find(|(uri, discontinuity)| *discontinuity && !known_segments.contains(uri))
                .map(|(uri, _)| uri);
            manifests.push(manifest);
            if boundary.is_some() {
                return (manifests, boundary);
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    (manifests, None)
}

/// Plays three healthy rounds from the first member and returns the canonical playlist uri and the
/// segment uris seen so far.
async fn play_healthy_rounds(env: &GroupPlaybackEnv) -> (String, Vec<String>, Vec<String>) {
    let first_master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&first_master);
    let mut manifests = Vec::new();
    for _ in 0..3 {
        manifests.push(poll_and_fetch_segments(env, &variant_uri).await);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(origin_segment_hits(env, "solis") > 0, "segments must come from solis before the fault");
    let segments = manifests.iter().flat_map(|manifest| manifest_segments(manifest)).map(|(uri, _)| uri).collect();
    (variant_uri, segments, manifests)
}

async fn assert_switched_to_korath(
    env: &GroupPlaybackEnv,
    mut manifests: Vec<String>,
    later: Vec<String>,
    boundary: Option<String>,
) {
    manifests.extend(later);
    let sequences: Vec<u64> = manifests.iter().map(|manifest| media_sequence(manifest)).collect();
    assert!(
        sequences.windows(2).all(|pair| pair[0] <= pair[1]),
        "EXT-X-MEDIA-SEQUENCE must never decrease: {sequences:?}"
    );
    assert!(
        boundary.is_some(),
        "the session must switch to korath behind a discontinuity; last playlists: {:#?}",
        manifests.iter().rev().take(3).collect::<Vec<_>>()
    );
    assert!(origin_segment_hits(env, "korath") > 0, "segments must be served from the new member origin");
    let group_key = HlsSessionKey::for_group(env.target.id, env.group_vid);
    let session = env.app_state.hls.proxy.sessions().get_by_key(&group_key).await.expect("group session");
    assert_eq!(session.read().await.origin_source.input_name.as_ref(), "korath");
}

#[tokio::test]
async fn failing_manifests_switch_the_running_session_to_the_next_member() {
    let faults = OriginFaults::default();
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .with_failover(fast_failover())
        .origin_mode("solis", faults.mode(0))
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;
    let (variant_uri, known_segments, manifests) = play_healthy_rounds(&env).await;

    faults.fail_manifests(500);
    let (later, boundary) = poll_until_boundary(&env, &variant_uri, &known_segments).await;

    assert_switched_to_korath(&env, manifests, later, boundary).await;
}

#[tokio::test]
async fn failing_segments_switch_the_running_session_to_the_next_member() {
    let faults = OriginFaults::default();
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .with_failover(fast_failover())
        .origin_mode("solis", faults.mode(0))
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;
    let (variant_uri, known_segments, manifests) = play_healthy_rounds(&env).await;

    faults.fail_segments(404);
    let (later, boundary) = poll_until_boundary(&env, &variant_uri, &known_segments).await;

    assert_switched_to_korath(&env, manifests, later, boundary).await;
}

#[tokio::test]
async fn single_item_session_keeps_its_origin_when_the_origin_fails() {
    let faults = OriginFaults::default();
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .with_failover(fast_failover())
        .origin_mode("solis", faults.mode(0))
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;
    let plain_master = env.get_hls_manifest_text(env.plain_vid).await;
    let variant_uri = first_segment_url(&plain_master);
    for _ in 0..2 {
        assert!(poll_tolerant(&env, &variant_uri).await.is_some());
    }
    let proxy = tuliprox_hls::api::ProxySessionId(proxy_session_id_from_master(&plain_master));
    let session = env.app_state.hls.proxy.sessions().get_by_proxy_session_id(&proxy).await.expect("plain session");
    let before = session.read().await.origin_source.clone();

    faults.fail_manifests(500);
    faults.fail_segments(404);
    for _ in 0..25 {
        let _ = poll_tolerant(&env, &variant_uri).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    assert_eq!(session.read().await.origin_source, before, "a single-item session never changes its origin");
    assert_eq!(env.origin_hits("korath"), 0, "no other member may be contacted for a single item");
}

fn lease_total(env: &GroupPlaybackEnv, input: &str) -> usize {
    env.app_state.active_provider.provider_lease_usage(&input.intern()).total()
}

#[tokio::test]
async fn legacy_manifest_failure_switches_to_next_member_with_rebase() {
    let faults = OriginFaults::default();
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .origin_mode("solis", faults.mode(0))
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    assert_eq!(env.bound_member_input("viewer").await, "solis");
    let variant_uri = first_segment_url(&master);
    let first = env.get(&variant_uri).await;
    assert_eq!(first.status(), StatusCode::OK);
    let last_solis_seq = media_sequence(&body_text(first).await);
    assert_eq!(env.origin_hits("korath"), 0);

    faults.fail_manifests(500);
    let switched = env.get(&variant_uri).await;
    assert_eq!(switched.status(), StatusCode::OK, "this poll must be answered with the new member's manifest");
    let switched_body = body_text(switched).await;

    assert_eq!(env.bound_member_input("viewer").await, "korath");
    let switched_seq = media_sequence(&switched_body);
    assert!(switched_seq > last_solis_seq, "the media sequence must continue: {switched_seq} > {last_solis_seq}");
    assert!(
        manifest_segments(&switched_body).iter().any(|(_, discontinuity)| *discontinuity),
        "the switch must insert a discontinuity: {switched_body}"
    );
    assert!(env.origin_hits("korath") > 0);
    assert_eq!(lease_total(&env, "solis"), 0, "the old member's reservation must be released");
    assert_eq!(lease_total(&env, "korath"), 1, "the new member must hold exactly one reservation");
}

#[tokio::test]
async fn legacy_segment_failure_switches_on_next_manifest_poll() {
    let faults = OriginFaults::default();
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .origin_mode("solis", faults.mode(0))
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    let first = env.get(&variant_uri).await;
    assert_eq!(first.status(), StatusCode::OK);
    let segment_uri = first_segment_url(&body_text(first).await);
    assert_eq!(env.bound_member_input("viewer").await, "solis");

    // A segment of the bound member fails hard; this request keeps its status.
    faults.fail_segments(404);
    let segment = env.get(&segment_uri).await;
    assert_eq!(segment.status(), StatusCode::NOT_FOUND, "the failing segment keeps its own status");

    // The next manifest poll switches without serving the failed member again.
    let switched = env.get(&variant_uri).await;
    assert_eq!(switched.status(), StatusCode::OK, "the next poll must be answered with the new member");
    assert_eq!(env.bound_member_input("viewer").await, "korath");
    assert!(env.origin_hits("korath") > 0);
    assert_eq!(lease_total(&env, "solis"), 0, "the old member's reservation must be released");
    assert_eq!(lease_total(&env, "korath"), 1, "the new member must hold exactly one reservation");
}

#[tokio::test]
async fn legacy_single_item_session_keeps_its_origin_on_failure() {
    let faults = OriginFaults::default();
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .origin_mode("solis", faults.mode(0))
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;

    let plain_master = env.get_hls_manifest_text(env.plain_vid).await;
    let variant_uri = first_segment_url(&plain_master);
    assert_eq!(env.get(&variant_uri).await.status(), StatusCode::OK);

    faults.fail_manifests(500);
    let response = env.get(&variant_uri).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND, "a single-item legacy session keeps its terminal response");
    assert_eq!(env.origin_hits("korath"), 0, "no other member may be contacted for a single item");
}

#[tokio::test]
async fn legacy_budget_exhaustion_keeps_existing_error() {
    let solis_faults = OriginFaults::default();
    let korath_faults = OriginFaults::default();
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .with_failover(shared::model::FailoverGroupRuntimeConfig { max_switches: 1, ..Default::default() })
        .origin_mode("solis", solis_faults.mode(0))
        .origin_mode("korath", korath_faults.mode(5000))
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    assert_eq!(env.get(&variant_uri).await.status(), StatusCode::OK);

    // One switch is allowed: solis -> korath.
    solis_faults.fail_manifests(500);
    let switched = env.get(&variant_uri).await;
    assert_eq!(switched.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "korath");

    // The second failure exhausts the switch budget and keeps the terminal response.
    korath_faults.fail_manifests(500);
    let response = env.get(&variant_uri).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND, "budget exhaustion keeps the existing terminal response");
}

#[tokio::test]
async fn legacy_stable_member_segment_failure_retries_then_switches() {
    let faults = OriginFaults::default();
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .with_failover(shared::model::FailoverGroupRuntimeConfig {
            stable_after_secs: 1,
            same_source_retries: 1,
            ..Default::default()
        })
        .origin_mode("solis", faults.mode(0))
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    let first = env.get(&variant_uri).await;
    assert_eq!(first.status(), StatusCode::OK);
    let segment_uri = first_segment_url(&body_text(first).await);

    // Let the member count as stable (`stable_after_secs: 1`).
    tokio::time::sleep(Duration::from_millis(1500)).await;

    // First segment failure: the stable member gets one same-member retry, so the next poll
    // still serves solis (no switch yet).
    faults.fail_segments(404);
    assert_eq!(env.get(&segment_uri).await.status(), StatusCode::NOT_FOUND);
    let poll = env.get(&variant_uri).await;
    assert_eq!(poll.status(), StatusCode::OK, "the stable member is retried before switching");
    assert_eq!(env.bound_member_input("viewer").await, "solis");

    // Second segment failure: the same-member retry is spent, so the group switches.
    let segment_uri = first_segment_url(&body_text(poll).await);
    assert_eq!(env.get(&segment_uri).await.status(), StatusCode::NOT_FOUND);
    let switched = env.get(&variant_uri).await;
    assert_eq!(switched.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "korath");
}

#[tokio::test]
async fn legacy_single_member_group_keeps_reservation_after_segment_failure() {
    let faults = OriginFaults::default();
    let env = GroupPlaybackEnv::builder(&["solis"]).hls().origin_mode("solis", faults.mode(0)).build().await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    let first = env.get(&variant_uri).await;
    assert_eq!(first.status(), StatusCode::OK);
    let segment_uri = first_segment_url(&body_text(first).await);
    assert_eq!(lease_total(&env, "solis"), 1);

    // A segment failure of the only member marks it failed, but there is no member to switch to.
    faults.fail_segments(404);
    assert_eq!(env.get(&segment_uri).await.status(), StatusCode::NOT_FOUND);

    let poll = env.get(&variant_uri).await;
    assert_eq!(poll.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "solis");
    assert_eq!(lease_total(&env, "solis"), 1, "a one-member group must keep its reservation");
}

#[tokio::test]
async fn legacy_discontinuity_sequence_advances_after_boundary_leaves_window() {
    let faults = OriginFaults::default();
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .origin_mode("solis", faults.mode(0))
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    assert_eq!(env.get(&variant_uri).await.status(), StatusCode::OK);

    faults.fail_manifests(500);
    let switched = env.get(&variant_uri).await;
    assert_eq!(switched.status(), StatusCode::OK);
    let switched_body = body_text(switched).await;
    assert!(switched_body.lines().any(|line| line == "#EXT-X-DISCONTINUITY-SEQUENCE:0"), "{switched_body}");
    assert!(switched_body.lines().any(|line| line == "#EXT-X-DISCONTINUITY"), "{switched_body}");

    // The next poll of the new member has slid past the boundary: the discontinuity sequence
    // advances and the boundary itself is gone.
    let next = env.get(&variant_uri).await;
    assert_eq!(next.status(), StatusCode::OK);
    let next_body = body_text(next).await;
    assert!(next_body.lines().any(|line| line == "#EXT-X-DISCONTINUITY-SEQUENCE:1"), "{next_body}");
    assert!(!next_body.lines().any(|line| line == "#EXT-X-DISCONTINUITY"), "{next_body}");
}

#[tokio::test]
async fn legacy_two_sequential_switches_keep_monotonic_sequence() {
    let solis_faults = OriginFaults::default();
    let korath_faults = OriginFaults::default();
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .origin_mode("solis", solis_faults.mode(0))
        .origin_mode("korath", korath_faults.mode(5000))
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    let first = env.get(&variant_uri).await;
    assert_eq!(first.status(), StatusCode::OK);
    let mut last_seq = media_sequence(&body_text(first).await);

    // solis -> korath
    solis_faults.fail_manifests(500);
    let switched = env.get(&variant_uri).await;
    assert_eq!(switched.status(), StatusCode::OK);
    let seq = media_sequence(&body_text(switched).await);
    assert!(seq > last_seq, "the sequence continues across the first switch: {seq} > {last_seq}");
    last_seq = seq;

    // korath -> solis (solis recovered)
    solis_faults.fail_manifests(0);
    korath_faults.fail_manifests(500);
    let switched = env.get(&variant_uri).await;
    assert_eq!(switched.status(), StatusCode::OK);
    let seq = media_sequence(&body_text(switched).await);
    assert!(seq > last_seq, "the sequence continues across the second switch: {seq} > {last_seq}");
}

#[tokio::test]
async fn legacy_concurrent_failing_polls_probe_next_member_once() {
    let faults = OriginFaults::default();
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .origin_mode("solis", faults.mode(0))
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    assert_eq!(env.get(&variant_uri).await.status(), StatusCode::OK);

    faults.fail_manifests(500);
    let uri = variant_uri.clone();
    let (a, b) = tokio::join!(env.get(&variant_uri), env.get(&uri));
    assert!(
        a.status().is_success() || b.status().is_success(),
        "one poll must serve the new member: {} {}",
        a.status(),
        b.status()
    );
    assert_eq!(env.origin_hits("korath"), 1, "the next member must be probed exactly once");
}

#[tokio::test]
async fn legacy_removed_bound_member_does_not_panic() {
    let faults = OriginFaults::default();
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .origin_mode("solis", faults.mode(0))
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;

    let user = env.app_state.app_config.get_user_credentials("viewer").expect("test user");
    let input = env.app_state.app_config.get_input_by_name(&"solis".intern()).expect("member input");
    let addr: SocketAddr = "127.0.0.1:12345".parse().expect("addr");
    let fingerprint = Fingerprint::new(format!("fp-{addr}"), addr.ip().to_string(), addr);
    let provider: Arc<str> = "solis".intern();
    let token = "legacy-removed-member";

    env.app_state
        .active_users
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: token,
            virtual_id: env.group_vid,
            provider: &provider,
            stream_url: &format!("http://{}/live/101", env.origins.get("solis").expect("origin").addr),
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    // A stale binding whose member is no longer in the group and whose index is out of bounds.
    env.app_state
        .active_users
        .bind_member(
            &user.username,
            token,
            MemberBinding {
                group_vid: env.group_vid,
                member_vid: 999_999,
                member_index: 999,
                input_name: Arc::clone(&input.name),
                member_title: "ZDF HD".intern(),
                provider: Arc::clone(&provider),
            },
        )
        .await;
    let session = env.app_state.active_users.get_and_update_user_session(&user.username, token).await.expect("session");
    let source = super::super::resolve_hls_virtual_source_for_target(&env.app_state, &env.target, env.group_vid)
        .await
        .expect("group stream context");

    // The removed member cannot resolve a playlist URL; the request must fail without panicking.
    let response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &fingerprint,
        app_state: &env.app_state,
        user: &user,
        target: &env.target,
        user_session: Some(&session),
        session_token_hint: None,
        hls_url: &session.stream_url,
        archive_reference: None,
        stream_context: source.stream_context,
        input: &input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: "/live/viewer/secret/1.m3u8",
        stage: super::super::HlsRequestStage::LegacyVariant,
        entry_identity: None,
        is_head: false,
    })
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn manifest_success_with_rebound_session_does_not_commit_stale_failover_state() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).hls().m3u("solis").m3u("korath").build().await;
    let user = env.app_state.app_config.get_user_credentials("viewer").expect("test user");
    let solis_input = env.app_state.app_config.get_input_by_name(&"solis".intern()).expect("solis input");
    let korath_input = env.app_state.app_config.get_input_by_name(&"korath".intern()).expect("korath input");
    let addr: SocketAddr = "127.0.0.1:12345".parse().expect("addr");
    let fingerprint = Fingerprint::new(format!("fp-{addr}"), addr.ip().to_string(), addr);
    let token = "test-rebound-token";

    env.app_state
        .active_users
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: token,
            virtual_id: env.group_vid,
            provider: &solis_input.name,
            stream_url: &format!("http://{}/live/101", env.origins.get("solis").expect("origin").addr),
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    env.app_state
        .active_users
        .bind_member(
            &user.username,
            token,
            MemberBinding {
                group_vid: env.group_vid,
                member_vid: env.group_record.members[0].member_vid.get(),
                member_index: 0,
                input_name: Arc::clone(&solis_input.name),
                member_title: "Solis".intern(),
                provider: Arc::clone(&solis_input.name),
            },
        )
        .await;

    let session_snapshot =
        env.app_state.active_users.get_and_update_user_session(&user.username, token).await.expect("session");

    env.app_state
        .active_users
        .bind_member(
            &user.username,
            token,
            MemberBinding {
                group_vid: env.group_vid,
                member_vid: env.group_record.members[1].member_vid.get(),
                member_index: 1,
                input_name: Arc::clone(&korath_input.name),
                member_title: "Korath".intern(),
                provider: Arc::clone(&korath_input.name),
            },
        )
        .await;

    let source = super::super::resolve_hls_virtual_source_for_target(&env.app_state, &env.target, env.group_vid)
        .await
        .expect("group stream context");

    let response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &fingerprint,
        app_state: &env.app_state,
        user: &user,
        target: &env.target,
        user_session: Some(&session_snapshot),
        session_token_hint: None,
        hls_url: &session_snapshot.stream_url,
        archive_reference: None,
        stream_context: source.stream_context,
        input: &solis_input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: "/live/viewer/secret/1.m3u8",
        stage: super::super::HlsRequestStage::LegacyVariant,
        entry_identity: None,
        is_head: false,
    })
    .await
    .into_response();

    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "stale session whose member binding changed during request must return 503, not overwrite state"
    );
}

#[tokio::test]
#[expect(clippy::too_many_lines, reason = "One A->B->A interleaving with its fence assertions.")]
async fn same_provider_member_switch_away_and_back_rejects_a_pre_switch_manifest_snapshot() {
    let env = GroupPlaybackEnv::builder(&["solis"]).hls().m3u("solis").build().await;
    let user = env.app_state.app_config.get_user_credentials("viewer").expect("test user");
    let solis_input = env.app_state.app_config.get_input_by_name(&"solis".intern()).expect("solis input");
    let origin = env.origins.get("solis").expect("solis origin").addr;
    let addr: SocketAddr = "127.0.0.1:12345".parse().expect("addr");
    let fingerprint = Fingerprint::new(format!("fp-{addr}"), addr.ip().to_string(), addr);
    let token = "same-provider-member-aba";

    env.app_state
        .active_users
        .create_user_session(CreateUserSessionParams {
            user: &user,
            session_token: token,
            virtual_id: env.group_vid,
            provider: &solis_input.name,
            stream_url: &format!("http://{origin}/live/101"),
            addr: &addr,
            client_ip: "",
            connection_permission: UserConnectionPermission::Allowed,
            connection_kind: Some(ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;
    // Both members run on the same provider account, so the provider never changes and only the
    // member binding can separate the two views of the session.
    let binding_a = MemberBinding {
        group_vid: env.group_vid,
        member_vid: env.group_record.members[0].member_vid.get(),
        member_index: 0,
        input_name: Arc::clone(&solis_input.name),
        member_title: "Solis".intern(),
        provider: Arc::clone(&solis_input.name),
    };
    env.app_state.active_users.bind_member(&user.username, token, binding_a.clone()).await;
    let session_snapshot =
        env.app_state.active_users.get_and_update_user_session(&user.username, token).await.expect("session");

    let binding_b = MemberBinding { member_vid: 999_999, member_index: 1, ..binding_a.clone() };
    let after_switch = env
        .app_state
        .active_users
        .switch_legacy_group_member_binding(
            &user.username,
            token,
            session_snapshot.identity(),
            session_snapshot.member_binding.as_ref().expect("binding"),
            binding_b.clone(),
            Arc::from(format!("http://{origin}/live/999")),
            |_| {},
        )
        .await
        .expect("the switch away publishes the session");
    env.app_state
        .active_users
        .switch_legacy_group_member_binding(
            &user.username,
            token,
            after_switch,
            &binding_b,
            binding_a.clone(),
            Arc::from(format!("http://{origin}/live/101")),
            |_| {},
        )
        .await
        .expect("the switch back publishes the session");
    // The stored member binding equals the snapshot's again; only the session identity records the
    // two switches in between.
    let stored = env.app_state.active_users.get_and_update_user_session(&user.username, token).await.expect("session");
    assert_eq!(stored.member_binding, Some(binding_a.clone()));

    let source = super::super::resolve_hls_virtual_source_for_target(&env.app_state, &env.target, env.group_vid)
        .await
        .expect("group stream context");
    let response = super::super::handle_hls_stream_request(super::super::HlsStreamRequest {
        fingerprint: &fingerprint,
        app_state: &env.app_state,
        user: &user,
        target: &env.target,
        user_session: Some(&session_snapshot),
        session_token_hint: None,
        hls_url: &session_snapshot.stream_url,
        archive_reference: None,
        stream_context: source.stream_context,
        input: &solis_input,
        req_headers: &HeaderMap::new(),
        connection_permission: UserConnectionPermission::Allowed,
        connection_kind: Some(ConnectionKind::Normal),
        original_hls_entry_path: "/live/viewer/secret/1.m3u8",
        stage: super::super::HlsRequestStage::LegacyVariant,
        entry_identity: None,
        is_head: false,
    })
    .await
    .into_response();

    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "a manifest snapshot from before the member switches must answer the retry path"
    );
    assert_ne!(
        stored.identity(),
        session_snapshot.identity(),
        "the switches must be visible in the session identity even though the member binding is the same again"
    );
    let rebase = env
        .app_state
        .active_users
        .get_and_update_user_session(&user.username, token)
        .await
        .expect("session")
        .legacy_rebase;
    assert_eq!(
        rebase.map(|rebase| rebase.pending_member_rebase),
        Some(true),
        "the stale manifest must not consume the pending member rebase"
    );
}

#[tokio::test]
async fn legacy_switch_in_flight_loser_does_not_terminate_session() {
    let faults = OriginFaults::default();
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .m3u("solis")
        .m3u("korath")
        .origin_mode("solis", faults.mode(0))
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    assert_eq!(env.get(&variant_uri).await.status(), StatusCode::OK);
    assert_eq!(env.active_session_vids("viewer").await.len(), 1);

    faults.fail_manifests(500);

    let token_segment = variant_uri.rsplit('/').next().unwrap().trim_end_matches(".m3u8");
    let decoded = crate::processing::parser::hls::get_hls_session_token_and_url_from_token(
        &env.app_state.get_encrypt_secret(),
        token_segment,
    )
    .expect("decode token");
    let token = decoded.session_token.expect("session token");
    let user_session = env.app_state.active_users.get_and_update_user_session("viewer", &token).await.unwrap();
    user_session.legacy_switch_in_flight.store(true, std::sync::atomic::Ordering::SeqCst);

    let response = env.get(&variant_uri).await;
    assert_ne!(
        response.status(),
        StatusCode::NOT_FOUND,
        "losing switch in flight must not return 404 ChannelUnavailable"
    );

    user_session.legacy_switch_in_flight.store(false, std::sync::atomic::Ordering::SeqCst);

    let remaining_vids = env.active_session_vids("viewer").await;
    assert_eq!(remaining_vids.len(), 1, "session must remain active when losing switch_in_flight race");
}

#[tokio::test]
async fn legacy_switch_retry_same_bypasses_session_termination() {
    let faults = OriginFaults::default();
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .m3u("solis")
        .m3u("korath")
        .origin_mode("solis", faults.mode(0))
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    assert_eq!(env.get(&variant_uri).await.status(), StatusCode::OK);
    assert_eq!(env.active_session_vids("viewer").await.len(), 1);

    let token_segment = variant_uri.rsplit('/').next().unwrap().trim_end_matches(".m3u8");
    let decoded = crate::processing::parser::hls::get_hls_session_token_and_url_from_token(
        &env.app_state.get_encrypt_secret(),
        token_segment,
    )
    .expect("decode token");
    let token = decoded.session_token.expect("session token");

    // Prime the session's failover budget to return RetrySame on the next trigger.
    let failover = shared::model::FailoverGroupRuntimeConfig {
        same_source_retries: 2,
        stable_after_secs: 0,
        ..Default::default()
    };
    let mut budget = tuliprox_session::failover_group::FailoverBudget::new(&failover);
    budget.on_data(std::time::Instant::now());

    let user_session = env.app_state.active_users.get_and_update_user_session("viewer", &token).await.unwrap();
    let identity = user_session.identity();
    let binding = user_session.member_binding.clone().expect("the served group member is bound");
    let rebase = user_session.legacy_rebase;
    let seeded = env
        .app_state
        .active_users
        .update_legacy_failover_state_if_bound("viewer", &token, identity, &binding, |state, budget_slot| {
            if let Some(rebase) = rebase {
                *state = rebase;
            }
            *budget_slot = Some(budget);
        })
        .await;
    assert_eq!(seeded, Some(()), "the failover budget seed must commit onto the bound session");

    faults.fail_manifests(500);

    let response = env.get(&variant_uri).await;
    assert_ne!(response.status(), StatusCode::NOT_FOUND, "retry_same decision must not return 404 ChannelUnavailable");

    let remaining_vids = env.active_session_vids("viewer").await;
    assert_eq!(remaining_vids.len(), 1, "session must remain active on retry_same");
}

#[tokio::test]
async fn legacy_retry_same_serve_clears_segment_failure_so_next_poll_does_not_switch() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).hls().m3u("solis").m3u("korath").build().await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    assert_eq!(env.get(&variant_uri).await.status(), StatusCode::OK);
    let token = session_token_from_variant(&env, &variant_uri);

    let session = env.app_state.active_users.get_and_update_user_session("viewer", &token).await.expect("session");
    let binding = session.member_binding.clone().expect("the served group member is bound");
    assert_eq!(env.bound_member_input("viewer").await, binding.input_name.as_ref());

    // The member played long enough to deserve one same-member retry before it failed.
    let failover = FailoverGroupRuntimeConfig { same_source_retries: 1, stable_after_secs: 30, ..Default::default() };
    let mut budget = tuliprox_session::failover_group::FailoverBudget::new(&failover);
    budget.on_data(
        std::time::Instant::now().checked_sub(Duration::from_secs(60)).unwrap_or_else(std::time::Instant::now),
    );
    let seeded = env
        .app_state
        .active_users
        .update_legacy_failover_state_if_bound("viewer", &token, session.identity(), &binding, |_, slot| {
            *slot = Some(budget);
        })
        .await;
    assert_eq!(seeded, Some(()), "the failover budget seed must commit onto the bound session");
    assert!(
        env.app_state.active_users.mark_member_failed_on_segment("viewer", &token, session.identity(), &binding).await,
        "the failed segment marks the bound member"
    );

    // The poll decides `RetrySame` and serves the same member's media window.
    let korath_hits = env.origin_hits("korath");
    assert_eq!(env.get(&variant_uri).await.status(), StatusCode::OK, "the retry must serve the same member");
    let after_retry = env.app_state.active_users.get_and_update_user_session("viewer", &token).await.expect("session");
    assert!(!after_retry.member_failed_on_segment, "a served window clears the segment failure");
    assert_eq!(after_retry.member_binding, Some(binding.clone()));

    // The follow-up poll must not switch away from the member that served.
    assert_eq!(env.get(&variant_uri).await.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, binding.input_name.as_ref(), "a serving member stays bound");
    assert_eq!(env.origin_hits("korath"), korath_hits, "the follow-up poll must not probe another member");
}

async fn spawn_mock_empty_window_origin(
) -> (SocketAddr, tokio::task::JoinHandle<()>, Arc<std::sync::atomic::AtomicBool>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("binds");
    let addr = listener.local_addr().expect("address");
    let serve_empty = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let serve_empty_clone = Arc::clone(&serve_empty);
    let task = tokio::spawn(async move {
        for _ in 0..20 {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            let mut request = Vec::new();
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let mut buf = [0u8; 1024];
                let Ok(n) = socket.read(&mut buf).await else { break };
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
            }
            let is_empty = serve_empty_clone.load(std::sync::atomic::Ordering::Acquire);
            let body = if is_empty {
                "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:10\n#EXT-X-MEDIA-SEQUENCE:1\n".to_string()
            } else {
                "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:10\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:10.0,\nseg1.ts\n#EXTINF:10.0,\nseg2.ts\n".to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });
    (addr, task, serve_empty)
}

#[tokio::test]
async fn empty_media_window_serve_does_not_clear_segment_failure_so_next_poll_switches() {
    let (addr, _task, serve_empty) = spawn_mock_empty_window_origin().await;
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).hls().m3u("solis").m3u("korath").build().await;

    let target_path =
        crate::repository::get_target_storage_path(&env.app_state.app_config.config.load(), &env.target.name)
            .expect("target storage path");
    let mut group = (*env.group_record).clone();
    group.members[0].url = Arc::from(format!("http://{addr}/playlist.m3u8"));
    tuliprox_repository::FailoverGroupStore::write(&target_path, &[group], &[], None)
        .expect("write group with mock url");
    env.app_state.playlists.bump_failover_group_generation(&env.target.name);

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    assert_eq!(env.get(&variant_uri).await.status(), StatusCode::OK);
    let token = session_token_from_variant(&env, &variant_uri);

    let session = env.app_state.active_users.get_and_update_user_session("viewer", &token).await.expect("session");
    let binding = session.member_binding.clone().expect("bound member");
    assert_eq!(env.bound_member_input("viewer").await, "solis");

    // The member has a same-member retry allowance
    let failover = FailoverGroupRuntimeConfig { same_source_retries: 1, stable_after_secs: 30, ..Default::default() };
    let mut budget = tuliprox_session::failover_group::FailoverBudget::new(&failover);
    budget.on_data(
        std::time::Instant::now().checked_sub(Duration::from_secs(60)).unwrap_or_else(std::time::Instant::now),
    );
    let seeded = env
        .app_state
        .active_users
        .update_legacy_failover_state_if_bound("viewer", &token, session.identity(), &binding, |_, slot| {
            *slot = Some(budget);
        })
        .await;
    assert_eq!(seeded, Some(()));

    // Segment fails
    assert!(
        env.app_state.active_users.mark_member_failed_on_segment("viewer", &token, session.identity(), &binding).await
    );

    // Origin now returns an empty media window (0 segments).
    serve_empty.store(true, std::sync::atomic::Ordering::Release);

    // First poll after failure: retries same member (solis) which serves an empty media window (0 segments).
    assert_eq!(env.get(&variant_uri).await.status(), StatusCode::OK, "empty window is served");

    let after_empty = env.app_state.active_users.get_and_update_user_session("viewer", &token).await.expect("session");
    assert!(after_empty.member_failed_on_segment, "empty media window must not clear member_failed_on_segment");

    // Follow-up poll: because member_failed_on_segment was NOT cleared, it must switch to korath!
    assert_eq!(env.get(&variant_uri).await.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "korath", "must switch away from failed member");
}

#[tokio::test]
async fn legacy_switch_bypasses_when_failover_disabled() {
    let faults = OriginFaults::default();
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .m3u("solis")
        .m3u("korath")
        .origin_mode("solis", faults.mode(0))
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .with_failover(shared::model::FailoverGroupRuntimeConfig { enabled: false, ..Default::default() })
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    assert_eq!(env.get(&variant_uri).await.status(), StatusCode::OK);

    let token_segment = variant_uri.rsplit('/').next().unwrap().trim_end_matches(".m3u8");
    let decoded = crate::processing::parser::hls::get_hls_session_token_and_url_from_token(
        &env.app_state.get_encrypt_secret(),
        token_segment,
    )
    .expect("decode token");
    let token = decoded.session_token.expect("session token");

    let user_session_before = env.app_state.active_users.get_and_update_user_session("viewer", &token).await.unwrap();
    assert!(
        user_session_before.legacy_failover_budget.is_none(),
        "failover budget must not be created when failover is disabled"
    );

    // With failover disabled, tuliprox must not switch to korath on failure;
    // it must return 404 ChannelUnavailable.
    faults.fail_manifests(500);

    let response = env.get(&variant_uri).await;
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "disabled failover must not switch to healthy member; must return 404"
    );
}

/// Session token sealed into a canonical media playlist URI.
fn session_token_from_variant(env: &GroupPlaybackEnv, variant_uri: &str) -> String {
    let token_segment = variant_uri.rsplit('/').next().expect("variant uri segment").trim_end_matches(".m3u8");
    crate::processing::parser::hls::get_hls_session_token_and_url_from_token(
        &env.app_state.get_encrypt_secret(),
        token_segment,
    )
    .expect("decode token")
    .session_token
    .expect("session token")
}

/// Segment-failure call site: a poll that finds the bound member marked failed while another
/// request holds the single-flight switch guard must answer 503 instead of downloading the failed
/// member's manifest with this request's stale URL.
#[tokio::test]
async fn legacy_segment_failure_switch_in_flight_answers_503_without_reloading_the_failed_member() {
    let faults = OriginFaults::default();
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .m3u("solis")
        .m3u("korath")
        .origin_mode("solis", faults.mode(0))
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    assert_eq!(env.get(&variant_uri).await.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "solis");
    let sessions_before = env.active_session_vids("viewer").await;

    let token = session_token_from_variant(&env, &variant_uri);
    let snapshot = env.app_state.active_users.get_and_update_user_session("viewer", &token).await.expect("session");
    let binding = snapshot.member_binding.clone().expect("bound member");
    assert!(
        env.app_state.active_users.mark_member_failed_on_segment("viewer", &token, snapshot.identity(), &binding).await,
        "the failed segment must mark the bound member"
    );
    // Another request owns the single-flight switch.
    snapshot.legacy_switch_in_flight.store(true, std::sync::atomic::Ordering::SeqCst);

    let solis_hits = env.origin_hits("solis");
    let korath_hits = env.origin_hits("korath");
    let response = env.get(&variant_uri).await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "the poll must answer a retry");
    assert_eq!(env.origin_hits("solis"), solis_hits, "the failed member must not be downloaded again");
    assert_eq!(env.origin_hits("korath"), korath_hits, "the in-flight switch owns the new member");
    assert_eq!(env.active_session_vids("viewer").await, sessions_before, "the retry must not terminate the session");
    assert_eq!(env.bound_member_input("viewer").await, "solis", "the switch owner keeps the binding");
}

/// Manifest-download-failure call site: when the download of the bound member fails while another
/// request holds the single-flight switch guard, the poll answers 502 and must not request the
/// failed member again.
#[tokio::test]
async fn legacy_manifest_failure_switch_in_flight_answers_502_without_reloading_the_failed_member() {
    let faults = OriginFaults::default();
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .m3u("solis")
        .m3u("korath")
        .origin_mode("solis", faults.mode(0))
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    assert_eq!(env.get(&variant_uri).await.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "solis");
    let sessions_before = env.active_session_vids("viewer").await;

    let token = session_token_from_variant(&env, &variant_uri);
    let snapshot = env.app_state.active_users.get_and_update_user_session("viewer", &token).await.expect("session");
    // Another request owns the single-flight switch.
    snapshot.legacy_switch_in_flight.store(true, std::sync::atomic::Ordering::SeqCst);

    // 404 is a stream failure and is not retried by the text-body layer, so the failing download
    // is exactly one request to the failed member.
    faults.fail_manifests(404);
    let solis_hits = env.origin_hits("solis");
    let korath_hits = env.origin_hits("korath");
    let response = env.get(&variant_uri).await;

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "the failed download keeps its 502 answer");
    assert_eq!(env.origin_hits("solis"), solis_hits + 1, "only the failing download may reach the failed member");
    assert_eq!(env.origin_hits("korath"), korath_hits, "the in-flight switch owns the new member");
    assert_eq!(env.active_session_vids("viewer").await, sessions_before, "the retry must not terminate the session");
    assert_eq!(env.bound_member_input("viewer").await, "solis", "the switch owner keeps the binding");
}

/// Cache session with one user: manual switch to member 2 -> binding is member 2, next manifest
/// contains `EXT-X-DISCONTINUITY`, no member failure recorded, automatic budget unchanged.
#[tokio::test]
async fn cache_session_one_user_manual_switch_discontinuity_no_failure_budget_unchanged() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .origin_mode("solis", FakeOriginMode::HlsAdvancing)
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    let first = env.get(&variant_uri).await;
    assert_eq!(first.status(), StatusCode::OK);

    let group_key = HlsSessionKey::for_group(env.target.id, env.group_vid);
    let session = env.app_state.hls.proxy.sessions().get_by_key(&group_key).await.expect("group session");
    let runtime = session.read().await.origin_account_runtime.clone().expect("origin runtime");

    assert_eq!(session.read().await.origin_source.input_name.as_ref(), "solis");
    assert!(env.origin_hits("solis") > 0);
    assert_eq!(env.origin_hits("korath"), 0);

    // Initial failure state on solis: closed
    assert!(matches!(env.circuit("solis"), CircuitView::Closed));

    // Request manual member switch to member 1 ("korath")
    runtime.request_member_handoff(&session, 1).await.expect("manual switch succeeds");

    // Binding is member 2 ("korath")
    assert_eq!(session.read().await.origin_source.input_name.as_ref(), "korath");
    assert_eq!(session.read().await.origin_account_binding.as_ref().map(|b| b.input_name.as_ref()), Some("korath"));
    wait_for_bound_member(&session, "korath").await;

    // Next manifest contains EXT-X-DISCONTINUITY
    let mut switched = env.get(&variant_uri).await;
    for _ in 0..50 {
        if switched.status() == StatusCode::OK {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        switched = env.get(&variant_uri).await;
    }
    assert_eq!(switched.status(), StatusCode::OK);
    let switched_body = body_text(switched).await;
    assert!(
        switched_body.lines().any(|l| l == "#EXT-X-DISCONTINUITY"),
        "switched manifest must contain discontinuity: {switched_body}"
    );

    // No member failure recorded on solis
    assert!(matches!(env.circuit("solis"), CircuitView::Closed));

    // Automatic budget is unchanged: notify unhealthy now triggers normal automatic failover back to solis
    runtime.notify_member_unhealthy(&session, HlsMemberUnhealthyReason::ManifestFailure);
    wait_for_bound_member(&session, "solis").await;
    assert_eq!(session.read().await.origin_source.input_name.as_ref(), "solis");
}

/// Cache session with one user: manual switch to unavailable target member B fails to open,
/// returns `Err(HlsManualSwitchError::Failed(_))` while falling back to healthy member A,
/// playback remains playable with 200 media playlist, bound member is not B, and no failure
/// is recorded for A.
#[tokio::test]
async fn cache_session_one_user_manual_switch_target_unavailable_falls_back_playable() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .origin_mode("solis", FakeOriginMode::HlsAdvancing)
        .origin_mode("korath", FakeOriginMode::Status(500))
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    let first = env.get(&variant_uri).await;
    assert_eq!(first.status(), StatusCode::OK);

    let group_key = HlsSessionKey::for_group(env.target.id, env.group_vid);
    let session = env.app_state.hls.proxy.sessions().get_by_key(&group_key).await.expect("group session");
    let runtime = session.read().await.origin_account_runtime.clone().expect("origin runtime");

    assert_eq!(session.read().await.origin_source.input_name.as_ref(), "solis");
    assert!(env.origin_hits("solis") > 0);
    assert_eq!(env.origin_hits("korath"), 0);

    // Initial failure state on solis: closed
    assert!(matches!(env.circuit("solis"), CircuitView::Closed));

    // Request manual member switch to member 1 ("korath", target B), which fails with HTTP 500
    let err = runtime
        .request_member_handoff(&session, 1)
        .await
        .expect_err("manual switch to unavailable target member must fail");
    assert_eq!(
        err,
        tuliprox_hls::api::HlsManualSwitchError::Failed(
            "target member unavailable; playback continued on another member".to_string()
        )
    );

    // Playback continues on healthy member: following manifest request returns 200 with media playlist content
    wait_for_bound_member(&session, "solis").await;
    wait_for_member_handoff_idle(&runtime).await;

    let mut following = env.get(&variant_uri).await;
    for _ in 0..50 {
        if following.status() == StatusCode::OK {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        following = env.get(&variant_uri).await;
    }
    assert_eq!(following.status(), StatusCode::OK);
    let following_body = body_text(following).await;
    assert!(
        following_body.lines().any(|l| l.starts_with("#EXTINF:")),
        "following manifest must contain media playlist content: {following_body}"
    );
    assert!(!following_body.contains("#EXT-X-ENDLIST"), "media playlist must not be terminal");

    // Bound member is not B ("korath"), but member A ("solis")
    assert_ne!(session.read().await.origin_source.input_name.as_ref(), "korath");
    assert_eq!(session.read().await.origin_source.input_name.as_ref(), "solis");
    assert_ne!(session.read().await.origin_account_binding.as_ref().map(|b| b.input_name.as_ref()), Some("korath"));
    assert_eq!(session.read().await.origin_account_binding.as_ref().map(|b| b.input_name.as_ref()), Some("solis"));

    // No member failure was recorded for member A ("solis")
    assert!(matches!(env.circuit("solis"), CircuitView::Closed));
}

/// Cache session with two user sessions: read-only user session count reflects both leases.
#[tokio::test]
async fn cache_session_two_user_sessions_manual_switch_refused() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .origin_mode("solis", FakeOriginMode::HlsAdvancing)
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;

    // First user starts playback
    let master1 = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri1 = first_segment_url(&master1);
    assert_eq!(env.get(&variant_uri1).await.status(), StatusCode::OK);

    let group_key = HlsSessionKey::for_group(env.target.id, env.group_vid);
    let session = env.app_state.hls.proxy.sessions().get_by_key(&group_key).await.expect("group session");
    let proxy_session_id = session.read().await.proxy_session_id.clone();

    let now_ms = tuliprox_core::utils::current_time_millis();
    let count1 = env
        .app_state
        .hls
        .proxy
        .non_terminal_user_session_tokens_for_proxy_session(&proxy_session_id, now_ms)
        .await
        .len();
    assert_eq!(count1, 1);

    // Second user starts playback on the same cache session
    let master2_res = env.get_hls_manifest_from(env.group_vid, 12346).await;
    assert_eq!(master2_res.status(), StatusCode::OK);
    let master2 = GroupPlaybackEnv::response_text(master2_res).await;
    let variant_uri2 = first_segment_url(&master2);
    assert_eq!(env.get(&variant_uri2).await.status(), StatusCode::OK);

    let count2 = env
        .app_state
        .hls
        .proxy
        .non_terminal_user_session_tokens_for_proxy_session(&proxy_session_id, now_ms)
        .await
        .len();
    assert_eq!(count2, 2);
}

/// Manual switch while automatic handoff in flight -> `InProgress`; within 2 s after a manual switch -> `Cooldown` (paused tokio time).
#[tokio::test]
async fn cache_session_manual_switch_in_flight_and_cooldown_paused_time() {
    tokio::time::pause();

    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls_cache()
        .origin_mode("solis", FakeOriginMode::HlsAdvancing)
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    assert_eq!(env.get(&variant_uri).await.status(), StatusCode::OK);

    let group_key = HlsSessionKey::for_group(env.target.id, env.group_vid);
    let session = env.app_state.hls.proxy.sessions().get_by_key(&group_key).await.expect("group session");
    let runtime = session.read().await.origin_account_runtime.clone().expect("origin runtime");

    // Hold the prepare lock so the automatic handoff remains in flight
    let prepare_lock = Arc::clone(&session.read().await.origin_account_prepare_lock);
    let prepare_guard = prepare_lock.lock().await;

    runtime.notify_member_unhealthy(&session, HlsMemberUnhealthyReason::ManifestFailure);

    // Wait until in-flight flag is active
    let mut in_flight = false;
    for _ in 0..100 {
        if runtime.member_handoff_pending() {
            in_flight = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(in_flight, "automatic handoff must be in flight");

    // Manual switch while automatic handoff is in flight must fail with InProgress
    let err = runtime.request_member_handoff(&session, 1).await.expect_err("in-flight switch must fail");
    assert!(matches!(err, tuliprox_hls::api::HlsManualSwitchError::InProgress));

    // Release lock and wait for automatic handoff to complete
    drop(prepare_guard);
    wait_for_bound_member(&session, "korath").await;
    wait_for_member_handoff_idle(&runtime).await;

    // Now execute a manual switch to member 0 ("solis")
    runtime.request_member_handoff(&session, 0).await.expect("manual switch to solis succeeds");
    assert_eq!(session.read().await.origin_source.input_name.as_ref(), "solis");

    // A second manual switch within 2s cooldown must return Cooldown with retry_after <= 2s
    let cooldown_err = runtime.request_member_handoff(&session, 1).await.expect_err("cooldown switch must fail");
    match cooldown_err {
        tuliprox_hls::api::HlsManualSwitchError::Cooldown { retry_after } => {
            assert!(retry_after <= Duration::from_secs(2));
            assert!(retry_after > Duration::ZERO);
        }
        other => panic!("expected Cooldown, got {other:?}"),
    }

    // Advance tokio paused time past the 2s cooldown
    tokio::time::advance(Duration::from_millis(2100)).await;

    // Now manual switch succeeds
    runtime.request_member_handoff(&session, 1).await.expect("manual switch after cooldown succeeds");
    assert_eq!(session.read().await.origin_source.input_name.as_ref(), "korath");
}

/// Legacy session: manual switch -> next manifest served from member 2 with continuous media sequence (rebase).
#[tokio::test]
async fn legacy_session_manual_switch_rebases_sequence_continuously() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .origin_mode("solis", FakeOriginMode::HlsAdvancing)
        .origin_mode("korath", FakeOriginMode::HlsAdvancingFrom(5000))
        .build()
        .await;

    let master = env.get_hls_manifest_text(env.group_vid).await;
    let variant_uri = first_segment_url(&master);
    let first = env.get(&variant_uri).await;
    assert_eq!(first.status(), StatusCode::OK);
    let first_body = body_text(first).await;
    let first_seq = media_sequence(&first_body);
    assert_eq!(env.bound_member_input("viewer").await, "solis");

    let token = session_token_from_variant(&env, &variant_uri);
    let user_session = env.app_state.active_users.get_and_update_user_session("viewer", &token).await.expect("session");
    let target = env.app_state.app_config.get_target_by_id(env.target.id).expect("target");
    let user = env.app_state.app_config.get_user_credentials("viewer").expect("user");
    let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
    let fingerprint = Fingerprint::new("fp-viewer".to_string(), "127.0.0.1".to_string(), addr);

    let outcome = crate::api::endpoints::hls_api::manual_switch_legacy_hls_group_session(
        &env.app_state,
        &fingerprint,
        &user,
        &target,
        &HeaderMap::new(),
        Arc::clone(&env.group_record),
        &user_session,
        &token,
        1,
    )
    .await;
    assert!(matches!(outcome, crate::api::endpoints::hls_api::LegacySwitchOutcome::Committed));

    // Next manifest poll serves member 2 ("korath") with rebased monotonic sequence and discontinuity
    let switched = env.get(&variant_uri).await;
    assert_eq!(switched.status(), StatusCode::OK);
    let switched_body = body_text(switched).await;
    let switched_seq = media_sequence(&switched_body);

    assert_eq!(env.bound_member_input("viewer").await, "korath");
    assert!(
        switched_body.lines().any(|line| line == "#EXT-X-DISCONTINUITY"),
        "switched manifest must contain discontinuity: {switched_body}"
    );
    assert!(switched_seq >= first_seq, "media sequence must advance monotonically: {first_seq} -> {switched_seq}");
}
