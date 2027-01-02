use super::{
    group_playback_support::{ts_fixture, GroupPlaybackEnv},
    support::FakeOriginMode,
};
use crate::{
    api::endpoints::v1_api_playlist::{playlist_recording_stream, RecordingStreamQuery},
    auth::create_access_token,
};
use axum::{
    extract::{Path as AxumPath, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use shared::{model::AdmissionStrategy, utils::Internable};
use std::{net::SocketAddr, sync::Arc};
use tuliprox_session::failover_group::CircuitView;

/// Occupies `input`'s own account so its next allocation must use an alias.
fn hold_input_account(env: &GroupPlaybackEnv, input: &str) {
    let held = env.app_state.active_provider.acquire_exact_connection_with_grace(
        &input.intern(),
        &SocketAddr::from(([127, 0, 0, 1], 201)),
        false,
        0,
        crate::api::model::ConnectionKind::Normal,
    );
    assert!(held.is_some(), "setup should occupy {input}'s own account");
}

#[tokio::test]
async fn xtream_group_playback_uses_member_input() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("korath", 2, 95)
        .with_qos("solis", 1, 20)
        .build()
        .await;
    let response = env.get_xtream_live(env.group_vid).await;
    assert_eq!(response.status(), 200);
    assert_eq!(env.origin_hits("korath"), 1);
    assert_eq!(env.origin_hits("solis"), 0);
}

#[tokio::test]
async fn group_member_alias_lease_plays_the_alias_url() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .max_connections("solis", 1)
        .alias("solis", "solis_alias")
        .with_qos("solis", 1, 95)
        .build()
        .await;
    hold_input_account(&env, "solis");

    assert_eq!(env.get_xtream_live(env.group_vid).await.status(), 200);
    assert_eq!(env.origin_hits("solis"), 0, "the input account URL must not be used while the alias holds the lease");
    assert_eq!(env.origin_hits("solis_alias"), 1, "the member URL must be mapped to the allocated alias account");
}

#[tokio::test]
async fn start_failover_moves_to_next_member_on_open_failure() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).origin_status("solis", 503).build().await;
    let response = env.get_xtream_live(env.group_vid).await;
    assert_eq!(response.status(), 200);
    assert_eq!(env.origin_hits("korath"), 1);
    assert!(matches!(env.circuit("solis"), CircuitView::Counting(1)));
}

#[tokio::test]
async fn capacity_rejection_moves_to_other_input_without_circuit() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).origin_status("solis", 429).build().await;
    let response = env.get_xtream_live(env.group_vid).await;
    assert_eq!(response.status(), 200);
    assert_eq!(env.origin_hits("korath"), 1);
    assert!(matches!(env.circuit("solis"), CircuitView::Closed));
}

#[tokio::test]
async fn non_ts_first_chunk_fails_over() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .origin_body("solis", "video/mp2t", b"Channel offline, please try later".to_vec())
        .build()
        .await;
    assert_eq!(env.get_xtream_live(env.group_vid).await.status(), 200);
    assert_eq!(env.origin_hits("korath"), 1);
    assert!(matches!(env.circuit("solis"), CircuitView::Counting(1)));
}

#[tokio::test]
async fn ts_with_leading_garbage_is_accepted() {
    let mut body = vec![0u8; 17];
    body.extend(ts_fixture());
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .origin_mode("solis", FakeOriginMode::FixedBytes(body))
        .build()
        .await;
    assert_eq!(env.get_xtream_live(env.group_vid).await.status(), 200);
    assert_eq!(env.origin_hits("korath"), 0);
}

#[tokio::test]
async fn auth_failure_counts_for_member_and_input() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).origin_status("solis", 401).build().await;
    assert_eq!(env.get_xtream_live(env.group_vid).await.status(), 200);
    assert_eq!(env.origin_hits("korath"), 1);
    assert!(matches!(env.circuit("solis"), CircuitView::Counting(1)));
    assert!(matches!(env.input_circuit("solis"), CircuitView::Closed)); // one member only, input stays closed
}

#[tokio::test]
async fn member_vid_request_plays_group_preferring_that_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).with_qos("korath", 2, 95).build().await;
    let response = env.get_xtream_live(env.member_vid("solis")).await;
    assert_eq!(response.status(), 200);
    assert_eq!((env.origin_hits("solis"), env.origin_hits("korath")), (1, 0)); // preferred despite lower QoS
}

#[tokio::test]
async fn favourite_copy_plays_as_group() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).with_favourite().with_qos("korath", 2, 95).build().await;
    assert_eq!(env.get_xtream_live(env.favourite_vid()).await.status(), 200);
    assert_eq!(env.origin_hits("korath"), 1);
}

#[tokio::test]
async fn non_group_playback_is_unchanged() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
    assert_eq!(env.get_xtream_live(env.plain_vid).await.status(), 200);
    assert_eq!(env.origin_hits("solis"), 1);
}

#[tokio::test]
async fn m3u_group_playback_uses_member_input() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).with_qos("korath", 2, 95).build().await;
    assert_eq!(env.get_m3u_live(env.group_vid).await.status(), 200);
    assert_eq!(env.origin_hits("solis"), 0);
}

#[tokio::test]
async fn stalker_member_url_resolved_after_selection() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).stalker("solis").with_qos("korath", 2, 95).build().await;
    assert_eq!(env.get_xtream_live(env.group_vid).await.status(), 200);
    assert_eq!(env.origin_hits("solis"), 0); // no Stalker create_link against the representative
}

#[tokio::test]
async fn admission_uses_group_vid_for_eviction() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .user_limit(1)
        .admission(vec![AdmissionStrategy::EvictUserSameIpOldest])
        .build()
        .await;
    let first = env.get_xtream_live(env.group_vid).await;
    assert_eq!(first.status(), 200);
    let second = env.get_xtream_live(env.plain_vid).await;
    assert_eq!(second.status(), 200);
    assert_eq!(env.active_session_vids("viewer").await, vec![env.plain_vid]); // group session evicted by its group vid
}

#[tokio::test]
async fn grace_hold_selects_member_only_after_hold_passes() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .user_limit(1)
        .admission(vec![AdmissionStrategy::GraceHoldStream])
        .build()
        .await;
    let _first = env.get_xtream_live(env.plain_vid).await;
    let slots_before = env.slots_in_use();
    let rejected = env.get_xtream_live(env.group_vid).await; // first stream still active → hold fails
    assert_ne!(rejected.status(), 200);
    assert_eq!(env.slots_in_use(), slots_before); // no member slot was taken during the hold
}

#[tokio::test]
async fn group_skips_member_in_maintenance() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).with_qos("solis", 1, 95).build().await;
    env.app_state.maintenance.add("solis", None, 1).await.expect("maintenance");
    assert_eq!(env.get_xtream_live(env.group_vid).await.status(), 200);
    assert_eq!((env.origin_hits("solis"), env.origin_hits("korath")), (0, 1));
}

#[tokio::test]
async fn group_with_all_members_in_maintenance_returns_maintenance() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
    env.app_state.maintenance.add("solis", None, 1).await.expect("maintenance");
    env.app_state.maintenance.add("korath", None, 1).await.expect("maintenance");
    let response = env.get_xtream_live(env.group_vid).await;
    assert_ne!(response.status(), 200);
    assert_eq!((env.origin_hits("solis"), env.origin_hits("korath")), (0, 0));
    assert_eq!(env.slots_in_use(), 0);
}

#[tokio::test]
async fn start_budget_bounds_all_attempts() {
    let blocked = Arc::new(tokio::sync::Notify::new());
    let failover_groups = shared::model::FailoverGroupsConfig {
        start: shared::model::FailoverGroupStartConfig { timeout_secs: 2, ..Default::default() },
        ..Default::default()
    };
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .origin_mode("solis", FakeOriginMode::BlockFirstChunk(Arc::clone(&blocked)))
        .origin_mode("korath", FakeOriginMode::BlockFirstChunk(Arc::clone(&blocked)))
        .with_failover_groups(failover_groups)
        .build()
        .await;
    let started = std::time::Instant::now();
    let response = env.get_xtream_live(env.group_vid).await;
    let elapsed = started.elapsed();
    blocked.notify_waiters();
    assert!(elapsed < std::time::Duration::from_millis(2_500), "start took {elapsed:?}");
    drop(response);
    // A failed open releases its slot once the dropped provider body completes.
    let released = async {
        while env.slots_in_use() != 0 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    assert!(tokio::time::timeout(std::time::Duration::from_secs(2), released).await.is_ok());
}

#[tokio::test]
async fn xtream_timeshift_outside_every_member_window_is_unavailable_without_origin_hit() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .without_plain_channel()
        .with_member_archives(&[Some(7), Some(7)])
        .with_member_catchup_disabled(&[true, false])
        .build()
        .await;

    let eight_days_ago = (chrono::Utc::now() - chrono::Duration::days(8)).format("%Y-%m-%d:%H-%M").to_string();
    let res = env.get_xtream_timeshift(env.group_vid, "60", &eight_days_ago).await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert_eq!(env.origin_hits("solis"), 0);
    assert_eq!(env.origin_hits("korath"), 0);

    // The enabled sibling still serves requests inside its window.
    let one_day_ago = (chrono::Utc::now() - chrono::Duration::days(1)).format("%Y-%m-%d:%H-%M").to_string();
    let res = env.get_xtream_timeshift(env.group_vid, "60", &one_day_ago).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(env.origin_hits("solis"), 0);
    assert_eq!(env.origin_hits("korath"), 1);
}

#[tokio::test]
async fn xtream_timeshift_routes_to_archive_member_and_builds_timeshift_url() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .without_plain_channel()
        // solis has no archive; korath has 7 days archive
        .with_member_archives(&[None, Some(7)])
        .build()
        .await;

    let now_minus_1_day = (chrono::Utc::now() - chrono::Duration::days(1)).format("%Y-%m-%d:%H-%M").to_string();
    let res = env.get_xtream_timeshift(env.group_vid, "60", &now_minus_1_day).await;
    assert_eq!(res.status(), 200);

    // Must route to korath (the only member covering the requested archive window)
    assert_eq!(env.origin_hits("solis"), 0);
    assert_eq!(env.origin_hits("korath"), 1);

    // Upstream request must hit the timeshift path with korath's stream id, NOT live/101
    let last_request = env.last_request_path("korath");
    assert!(last_request.contains("/timeshift/"), "Upstream must receive timeshift request, got: {last_request}");
    assert!(last_request.contains(&env.member_stream_id("korath")), "Upstream must receive member stream id");
}

#[tokio::test]
async fn start_failover_to_second_archive_member_when_first_fails() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .without_plain_channel()
        // solis has archive but returns 503; korath has archive and succeeds
        .with_member_archives(&[Some(7), Some(7)])
        .origin_status("solis", 503)
        .build()
        .await;

    let now_minus_1_day = (chrono::Utc::now() - chrono::Duration::days(1)).format("%Y-%m-%d:%H-%M").to_string();
    let res = env.get_xtream_timeshift(env.group_vid, "60", &now_minus_1_day).await;
    assert_eq!(res.status(), 200);

    // Must have tried solis first, failed, and then opened korath
    assert_eq!(env.origin_hits("solis"), 1);
    assert_eq!(env.origin_hits("korath"), 1);
}

#[tokio::test]
async fn m3u_catchup_resolves_group_vid_and_streams_archive() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .without_plain_channel()
        .m3u("korath")
        .with_member_archives(&[None, Some(7)])
        .build()
        .await;

    let utc = (chrono::Utc::now() - chrono::Duration::hours(2)).timestamp();
    let res = env.get_m3u_catchup(env.group_vid, utc, 3600).await;
    assert_eq!(res.status(), 200);

    assert_eq!(env.origin_hits("solis"), 0);
    assert_eq!(env.origin_hits("korath"), 1);
    let last_request = env.last_request_path("korath");
    assert!(last_request.contains("/catchup"), "Upstream must receive catchup request, got: {last_request}");
}

#[tokio::test]
async fn failover_group_short_epg_emits_has_archive_when_second_member_has_archive() {
    let now = chrono::Utc::now().timestamp();
    let mut programme =
        shared::model::EpgProgramme::new(now - 3600, now + 3600, shared::utils::Internable::intern("zdf.de"));
    programme.title = Some(shared::utils::Internable::intern("Heute"));
    let epg = crate::model::Epg {
        priority: 0,
        logo_override: false,
        attributes: None,
        children: vec![Arc::new(shared::model::EpgChannel {
            id: shared::utils::Internable::intern("zdf.de"),
            title: Some(shared::utils::Internable::intern("ZDF")),
            icon: None,
            programmes: vec![programme],
        })],
        channel_sources: None,
        input_name: None,
        generated: std::sync::Arc::default(),
    };

    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .without_plain_channel()
        .m3u("solis")
        // solis has no archive; korath has 7 days archive
        .with_member_archives(&[None, Some(7)])
        .with_epg(epg, "zdf.de")
        .build()
        .await;

    let res = env.get_xtream_short_epg(env.group_vid).await;
    assert_eq!(res.status(), 200);
    let body = GroupPlaybackEnv::response_text(res).await;
    let json: serde_json::Value = serde_json::from_str(&body).expect("valid json");

    let listings = json["epg_listings"].as_array().expect("epg listings");
    assert!(!listings.is_empty(), "must have epg listings");
    assert_eq!(listings[0]["has_archive"], 1, "Short EPG must advertise archive for group");
}

#[tokio::test]
async fn archive_member_order_ranks_capable_members_and_caps_by_max_attempts() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .without_plain_channel()
        .with_member_archives(&[None, Some(7)])
        .build()
        .await;

    let now_ts = chrono::Utc::now().timestamp();
    let start_ts = now_ts - 3600;
    let order = crate::api::api_utils::failover_group::archive_member_order(
        &env.app_state,
        &env.target,
        &env.group_record,
        start_ts,
        false,
    );
    // korath (index 1) has 7 days archive covering start_ts; solis (index 0) has none
    assert_eq!(order, vec![1]);
}

#[tokio::test]
async fn archive_member_order_leaves_out_members_in_maintenance() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .without_plain_channel()
        .with_member_archives(&[Some(7), Some(7)])
        .build()
        .await;
    let start_ts = chrono::Utc::now().timestamp() - 3600;
    let order = |bypass| {
        crate::api::api_utils::failover_group::archive_member_order(
            &env.app_state,
            &env.target,
            &env.group_record,
            start_ts,
            bypass,
        )
    };
    assert_eq!(order(false), vec![0, 1]);

    env.app_state.maintenance.add("solis", None, 1).await.expect("maintenance");
    assert_eq!(order(false), vec![1]);
    assert_eq!(order(true), vec![0, 1], "recordings play inputs in maintenance");

    env.app_state.maintenance.add("korath", None, 1).await.expect("maintenance");
    assert_eq!(order(false), vec![0], "one member answers with the maintenance stream");
}

#[tokio::test]
async fn timeshift_failover_skips_candidate_returning_custom_video_and_cleans_up() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .without_plain_channel()
        .channel_unavailable_video()
        .origin_status("solis", 503)
        .with_member_archives(&[Some(7), Some(7)])
        .build()
        .await;

    let now_minus_1_day = (chrono::Utc::now() - chrono::Duration::days(1)).format("%Y-%m-%d:%H-%M").to_string();
    let res = env.get_xtream_timeshift(env.group_vid, "60", &now_minus_1_day).await;
    assert_eq!(res.status(), 200);

    // solis returned 503, which channel_unavailable_video wrapped into a 200 custom video.
    // Finding 3: Outcome decides failure from stream details (not HTTP 200), so failover continues.
    assert_eq!(env.origin_hits("solis"), 1);
    assert_eq!(env.origin_hits("korath"), 1);

    // Finding 2: solis's session/lease was terminated before korath was opened; only korath's session remains.
    assert_eq!(env.active_session_vids("viewer").await, vec![env.group_vid]);
}

#[tokio::test]
async fn xtream_timeshift_candidates_keep_the_entry_identity_after_first_cleanup() {
    use crate::{api::api_utils::create_catchup_session_key, auth::Fingerprint, model::ProxyUserCredentials};
    use tuliprox_session::ResolvedIdentity;

    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .without_plain_channel()
        .channel_unavailable_video()
        .origin_status("solis", 503)
        .with_member_archives(&[Some(7), Some(7)])
        .build()
        .await;

    let start = (chrono::Utc::now() - chrono::Duration::days(1)).format("%Y-%m-%d:%H-%M").to_string();
    let action_path = format!("60/{start}");
    let addr: SocketAddr = "127.0.0.1:12345".parse().expect("addr");
    let tp_token =
        create_catchup_session_key(&ResolvedIdentity::Tp("start-1".to_string()), "viewer", env.group_vid, &action_path);
    let classic_token = create_catchup_session_key(
        &ResolvedIdentity::Classic("127.0.0.1|".to_string()),
        "viewer",
        env.group_vid,
        &action_path,
    );

    let mut user = ProxyUserCredentials::default();
    user.username = "viewer".to_string();
    let bound = Fingerprint::new("127.0.0.1|".to_string(), "127.0.0.1".to_string(), addr)
        .with_tp_session_id(Some("start-1".into()));
    assert_eq!(
        env.app_state.active_users.resolve_identity("viewer", &bound).await,
        ResolvedIdentity::Tp("start-1".to_string())
    );
    env.app_state
        .active_users
        .create_user_session(crate::api::model::CreateUserSessionParams {
            user: &user,
            session_token: &tp_token,
            virtual_id: env.group_vid,
            provider: "solis",
            stream_url: "http://127.0.0.1:1/timeshift/100.ts",
            addr: &addr,
            client_ip: "127.0.0.1",
            connection_permission: shared::model::UserConnectionPermission::Allowed,
            connection_kind: Some(crate::api::model::ConnectionKind::Normal),
            socket_bound: false,
        })
        .await;

    let res = env.get_xtream_timeshift(env.group_vid, "60", &start).await;
    assert_eq!(res.status(), 200);
    assert_eq!(env.origin_hits("solis"), 1);
    assert_eq!(env.origin_hits("korath"), 1);
    assert_eq!(
        env.app_state.active_users.get_user_session("viewer", &tp_token).await.map(|session| session.token),
        Some(tp_token)
    );
    assert_eq!(
        env.app_state.active_users.get_user_session("viewer", &classic_token).await.map(|session| session.token),
        None
    );
}

#[tokio::test]
async fn xtream_catchup_table_virtual_id_resolves_group_and_plays() {
    use axum::http::Request;
    use tower::ServiceExt;

    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .without_plain_channel()
        .with_member_archives(&[Some(7), Some(7)])
        .origin_body(
            "solis",
            "application/json",
            br#"{"epg_listings":[{"id":"999","title":"Program 1","start":"2026-01-01 12:00:00","end":"2026-01-01 13:00:00"}]}"#.to_vec(),
        )
        .build()
        .await;

    let uri = format!(
        "/player_api.php?username=viewer&password=secret&action=get_simple_data_table&stream_id={}",
        env.group_vid
    );
    let mut req = Request::builder().uri(uri).body(axum::body::Body::empty()).expect("request builder");
    req.extensions_mut().insert(axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
    let res = env.router.clone().oneshot(req).await.expect("endpoint response");
    assert_eq!(res.status(), 200);

    let body = GroupPlaybackEnv::response_text(res).await;
    let json: serde_json::Value = serde_json::from_str(&body).expect("valid json");
    let listings = json["epg_listings"].as_array().expect("epg listings array");
    assert_eq!(listings.len(), 1);
    let mapped_id_str = listings[0]["id"].as_str().expect("mapped program id string");
    let mapped_id: u32 = mapped_id_str.parse().expect("parsed program virtual id");

    // Play the timeshift stream using the program's mapped virtual id.
    // solis returns application/json (fails TS chunk check), so failover proceeds to korath.
    let now_minus_1_day = (chrono::Utc::now() - chrono::Duration::days(1)).format("%Y-%m-%d:%H-%M").to_string();
    let stream_res = env.get_xtream_timeshift(mapped_id, "60", &now_minus_1_day).await;
    assert_eq!(stream_res.status(), 200);

    // Group was resolved from program virtual id; member solis was routed for timeshift
    assert_eq!(env.origin_hits("solis"), 2);
    let last_request = env.last_request_path("solis");
    assert!(last_request.contains("/timeshift/"), "Upstream must receive timeshift request, got: {last_request}");
}

#[tokio::test]
async fn failed_m3u_client_group_stream_records_one_member_failure() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .without_plain_channel()
        .m3u("solis")
        .m3u("korath")
        .with_member_archives(&[Some(7), Some(7)])
        .origin_status("solis", 503)
        .build()
        .await;

    let utc = (chrono::Utc::now() - chrono::Duration::hours(2)).timestamp();
    let res = env.get_m3u_catchup(env.group_vid, utc, 3600).await;
    assert_eq!(res.status(), 200);

    assert_eq!(env.circuit("solis"), CircuitView::Counting(1));
}

#[tokio::test]
async fn recording_starts_on_its_reserved_member_and_opens_no_second_handle() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).max_connections("solis", 1).build().await;

    // Acquire download connection on solis. With max_connections=1, solis is now fully saturated.
    let input_name = "solis".intern();
    let reserved = env
        .app_state
        .active_provider
        .acquire_connection_for_download(&input_name, 0)
        .expect("pre-acquired download connection");
    let alloc_id = reserved.allocation_id;

    // Request recording stream on the group VID with provider_allocation_id
    let token =
        create_access_token(&env.app_state.app_config.access_token_secret, 60, crate::auth::scope::INTERNAL_PLAYER);
    let fingerprint =
        crate::api::api_utils::tests::support::create_test_fingerprint("127.0.0.1:55331".parse().unwrap());

    let response = playlist_recording_stream(
        fingerprint,
        axum::http::Method::GET,
        AxumPath((token, "live".to_string(), env.group_vid)),
        Query(RecordingStreamQuery {
            target_name: env.target.name.clone(),
            input_name: "solis".to_string(),
            provider_allocation_id: Some(alloc_id),
            join_shared: None,
            priority: Some(0),
        }),
        State(Arc::clone(&env.app_state)),
        HeaderMap::new(),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    // Provider connection count for solis must be exactly 1 (the claimed pre-acquired handle, no second handle opened)
    assert_eq!(env.app_state.active_provider.get_provider_connections_count(), 1);
    assert_eq!(env.origin_hits("solis"), 1);
    assert_eq!(env.origin_hits("korath"), 0);
}

#[tokio::test]
async fn recording_moves_to_the_next_member_when_its_reserved_one_fails() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).origin_status("solis", 503).build().await;
    let reserved = env
        .app_state
        .active_provider
        .acquire_connection_for_download(&"solis".intern(), 0)
        .expect("pre-acquired download connection");
    let token =
        create_access_token(&env.app_state.app_config.access_token_secret, 60, crate::auth::scope::INTERNAL_PLAYER);

    let response = playlist_recording_stream(
        crate::api::api_utils::tests::support::create_test_fingerprint("127.0.0.1:55332".parse().unwrap()),
        axum::http::Method::GET,
        AxumPath((token, "live".to_string(), env.group_vid)),
        Query(RecordingStreamQuery {
            target_name: env.target.name.clone(),
            input_name: "solis".to_string(),
            provider_allocation_id: Some(reserved.allocation_id),
            join_shared: None,
            priority: Some(0),
        }),
        State(Arc::clone(&env.app_state)),
        HeaderMap::new(),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(env.origin_hits("solis"), 1, "the reserved member is tried first");
    assert_eq!(env.origin_hits("korath"), 1, "the recording goes on with the next member");
    assert_eq!(env.app_state.active_provider.get_provider_connections_count(), 1, "the failed member's slot is free");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn group_member_bind_rejects_stale_binding_generation_and_releases_member_handle() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::Notify,
    };

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind gate origin");
    let origin_addr = listener.local_addr().expect("origin addr");
    let entered_task = Arc::clone(&entered);
    let release_task = Arc::clone(&release);
    tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut req = Vec::new();
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let mut buf = [0_u8; 512];
                let Ok(n) = socket.read(&mut buf).await else { return };
                if n == 0 {
                    return;
                }
                req.extend_from_slice(&buf[..n]);
            }
            entered_task.notify_one();
            release_task.notified().await;
            let head = "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nConnection: close\r\n\r\n";
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&ts_fixture()).await;
            let _ = socket.flush().await;
        }
    });

    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .with_qos("korath", 2, 10)
        .build()
        .await;

    // Point solis input URL to our gated origin so opening the first member pauses mid-open.
    let mut sources = (**env.app_state.app_config.sources.load()).clone();
    for input in &mut sources.inputs {
        if input.name.as_ref() == "solis" {
            let mut updated = (**input).clone();
            updated.url = format!("http://{origin_addr}");
            *input = Arc::new(updated);
        }
    }
    env.app_state.app_config.sources.store(Arc::new(sources));

    let mut group_record_inner = (*env.group_record).clone();
    for member in &mut group_record_inner.members {
        if member.input_name.as_ref() == "solis" {
            member.url = format!("http://{origin_addr}/live/viewer/secret/101.ts").intern();
        }
    }
    let group_record = Arc::new(group_record_inner);
    let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer user");
    let addr: SocketAddr = "127.0.0.1:55340".parse().unwrap();
    let fp = crate::api::api_utils::tests::support::create_test_fingerprint(addr);
    let session_token = "group-race-token";
    let mut channel = crate::api::api_utils::tests::support::create_test_live_channel(&format!(
        "http://{origin_addr}/live/viewer/secret/101.ts"
    ));
    channel.target_id = env.target.id;
    channel.virtual_id = env.group_vid;
    channel.group_virtual_id = Some(env.group_vid);

    let app_state = Arc::clone(&env.app_state);
    let target = Arc::clone(&env.target);
    let user_req = user.clone();
    let req_handle = tokio::spawn(async move {
        crate::api::api_utils::stream_response(
            &fp,
            &app_state,
            session_token,
            None,
            channel,
            crate::api::api_utils::PlaybackSource::Group {
                group: group_record,
                mode: tuliprox_session::failover_group::SelectionMode::Live,
                prefer: None,
                member_requested: false,
            },
            None,
            &HeaderMap::new(),
            &target,
            &user_req,
            shared::model::UserConnectionPermission::Allowed,
            crate::api::model::ConnectionKind::Normal,
            false,
            None,
            false,
            false,
            false,
        )
        .await
        .into_response()
    });

    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("group open must reach gated origin");

    // Concurrent member switch advances binding_generation while keeping the same incarnation.
    let winning_binding = tuliprox_session::MemberBinding {
        group_vid: env.group_vid,
        member_vid: 9999,
        member_index: 1,
        input_name: "korath".intern(),
        member_title: "Korath Winner".intern(),
        provider: "korath".intern(),
    };
    env.app_state.active_users.bind_member(&user.username, session_token, winning_binding.clone()).await;

    release.notify_one();
    let resp = tokio::time::timeout(std::time::Duration::from_secs(2), req_handle)
        .await
        .expect("group request must finish")
        .expect("join");

    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        resp.headers().get(shared::model::HEADER_TULIPROX_REJECTION).and_then(|v| v.to_str().ok()),
        Some("admission_rejected")
    );
    assert_eq!(
        env.app_state.active_provider.get_provider_connections_count(),
        0,
        "rejected group member bind must release its opened provider handle"
    );
    let session = env
        .app_state
        .active_users
        .get_user_session(&user.username, session_token)
        .await
        .expect("winning session must remain alive");
    assert_eq!(session.member_binding, Some(winning_binding));
}

/// One user connection, one provider connection and an archive of seven days.
async fn single_slot_archive_env(archive_type: &str, archive: &[u8]) -> GroupPlaybackEnv {
    // The same origin answers live requests, where a body with a length is a clip file.
    let origin = if archive_type == "video/mp2t" {
        FakeOriginMode::FixedBytes(archive.to_vec())
    } else {
        FakeOriginMode::Body { content_type: archive_type.to_string(), bytes: archive.to_vec() }
    };
    GroupPlaybackEnv::builder(&["korath"])
        .max_connections("korath", 1)
        .user_limit(1)
        .admission(vec![])
        .with_member_archives(&[Some(7)])
        .origin_mode("korath", origin)
        .build()
        .await
}

fn archive_start(hours_ago: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::hours(hours_ago)).format("%Y-%m-%d:%H-%M").to_string()
}

/// Reads some media, closes the connection and waits until only the reservation for a reconnect is left.
async fn read_and_close(env: &GroupPlaybackEnv, response: axum::response::Response) {
    assert_eq!(response.status(), StatusCode::OK);
    let (read, _) =
        super::group_playback_support::read_body_until(response, std::time::Duration::from_secs(2), |bytes| {
            !bytes.is_empty()
        })
        .await;
    assert!(!read.is_empty(), "the archive must deliver media");
    let released = async {
        while env.slots_in_use() != 0
            || env.app_state.active_users.user_connections("viewer").await != 0
            || env.app_state.active_provider.provider_lease_usage(&"korath".intern()).idle != 1
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(2), released).await.expect("closed archive must turn idle");
}

/// Watches the archive for a moment and closes the connection.
async fn watch_archive_and_close(env: &GroupPlaybackEnv, start: &str) {
    read_and_close(env, env.get_xtream_timeshift(env.member_vid("korath"), "60", start).await).await;
    assert_eq!(env.origin_hits("korath"), 1);
}

#[tokio::test]
async fn live_after_closed_timeshift_starts_at_once() {
    let env = single_slot_archive_env("video/mp2t", &ts_fixture()).await;
    watch_archive_and_close(&env, &archive_start(3)).await;

    let live = env.get_xtream_live(env.member_vid("korath")).await;

    assert_eq!(live.status(), StatusCode::OK);
    assert_eq!(live.headers().get("x-tuliprox-fallback"), None);
    assert_eq!(env.origin_hits("korath"), 2);
    assert!(env.last_request_path("korath").starts_with("/live/"), "{}", env.last_request_path("korath"));
}

/// A byte range on the open archive takes the reopen path, which writes the session again.
#[tokio::test]
async fn live_after_a_range_request_on_the_timeshift_starts_at_once() {
    let env = single_slot_archive_env("video/mp2t", &ts_fixture()).await;
    // Only a channel outside of a group takes that path.
    let (vid, start) = (env.plain_vid, archive_start(3));
    read_and_close(&env, env.get_xtream_timeshift(vid, "60", &start).await).await;
    read_and_close(&env, env.get_xtream_timeshift_with_range(vid, "60", &start, "bytes=188-").await).await;
    assert_eq!(env.origin_hits("korath"), 2);

    let live = env.get_xtream_live(vid).await;

    assert_eq!(live.status(), StatusCode::OK);
    assert_eq!(env.origin_hits("korath"), 3);
}

#[tokio::test]
async fn timeshift_seek_to_another_start_reuses_the_only_slot() {
    let env = single_slot_archive_env("video/mp2t", &ts_fixture()).await;
    watch_archive_and_close(&env, &archive_start(3)).await;

    let seek = env.get_xtream_timeshift(env.member_vid("korath"), "60", &archive_start(2)).await;

    assert_eq!(seek.status(), StatusCode::OK);
    assert_eq!(seek.headers().get("x-tuliprox-fallback"), None);
    assert_eq!(env.origin_hits("korath"), 2);
}

#[tokio::test]
async fn closed_timeshift_keeps_its_slot_against_another_player() {
    let env = single_slot_archive_env("video/mp2t", &ts_fixture()).await;
    watch_archive_and_close(&env, &archive_start(3)).await;

    let other = env.get_xtream_live_as(env.member_vid("korath"), "other-player/1.0").await;

    drop(other);
    assert_eq!(env.origin_hits("korath"), 1, "another player must not take the waiting slot");
    assert_eq!(env.app_state.active_provider.provider_lease_usage(&"korath".intern()).idle, 1);
}

#[tokio::test]
async fn reopened_timeshift_keeps_its_session() {
    let env = single_slot_archive_env("video/mp2t", &ts_fixture()).await;
    let start = archive_start(3);
    watch_archive_and_close(&env, &start).await;

    let again = env.get_xtream_timeshift(env.member_vid("korath"), "60", &start).await;

    assert_eq!(again.status(), StatusCode::OK);
    assert_eq!(again.headers().get("x-tuliprox-fallback"), None);
    assert_eq!(env.origin_hits("korath"), 2);
    // A member request plays as the group, and the reopened archive did not add a second session.
    assert_eq!(env.active_session_vids("viewer").await, vec![env.group_vid]);
}

/// An HLS archive has no open connection between two segments, so its session may still be watched.
#[tokio::test]
async fn hls_timeshift_is_not_ended_by_another_playback() {
    let manifest = b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:6.0,\nseg1.ts\n#EXTINF:6.0,\nseg2.ts\n#EXT-X-ENDLIST\n";
    let env = single_slot_archive_env("application/vnd.apple.mpegurl", manifest).await;
    let archive = env.get_xtream_timeshift(env.member_vid("korath"), "60", &archive_start(3)).await;
    assert_eq!(archive.status(), StatusCode::OK);
    drop(archive);
    let vids = env.active_session_vids("viewer").await;

    assert_eq!(vids, vec![env.group_vid], "the HLS archive must have a session");

    let live = env.get_xtream_live(env.member_vid("korath")).await;
    assert_eq!(live.status(), StatusCode::OK);

    assert_eq!(
        env.active_session_vids("viewer").await,
        vec![env.group_vid, env.group_vid],
        "the HLS archive must keep its session beside the live one"
    );
}
