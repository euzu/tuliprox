use super::group_playback_support::{disable_burst, member_ts, FakeOriginMode, GroupPlaybackEnv};
use axum::{http::StatusCode, response::Response};
use futures::StreamExt;
use std::{sync::Arc, time::Duration};

const SOLIS_PID: u16 = 0x100;
const KORATH_PID: u16 = 0x200;

/// Drives a manual switch of the running stream behind `response` and drains
/// its body until the switch settles, then drops the body.
async fn manual_switch(env: &GroupPlaybackEnv, response: Response, target: &str) -> Result<(), String> {
    let streams = env.app_state.active_users.active_streams().await;
    let stream = streams.first().ok_or_else(|| "no active stream".to_string())?;
    let registry = Arc::clone(&env.app_state.failover_switch_registry);
    let stream_uid = stream.uid;
    let is_shared = stream.channel.shared;
    let target_id = stream.channel.target_id;
    let group_vid = stream.channel.group_virtual_id.unwrap_or(stream.channel.virtual_id);
    let member_vid_target = env.member_vid(target);
    let switch = tokio::spawn(async move {
        registry
            .switch_stream(stream_uid, is_shared, target_id, group_vid, member_vid_target)
            .await
            .map_err(|e| e.to_string())
    });
    let mut body = response.into_body().into_data_stream();
    let drain = tokio::time::timeout(Duration::from_secs(10), async {
        while !switch.is_finished() {
            match body.next().await {
                Some(Ok(_)) => {}
                Some(Err(_)) | None => break,
            }
        }
    });
    let _ = drain.await;
    if !switch.is_finished() {
        switch.abort();
        return Err("switch did not settle".to_string());
    }
    let result = switch.await.map_err(|e| e.to_string())?;
    drop(body);
    result
}

async fn preference(env: &GroupPlaybackEnv) -> Option<u32> {
    env.app_state.active_users.manual_switch_preference("viewer", "127.0.0.1", env.target.id, env.group_vid).await
}

#[tokio::test]
async fn range_request_uses_bound_member_input_not_representative() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).with_qos("korath", 2, 95).build().await;
    let initial = env.get_xtream_live(env.group_vid).await;
    assert_eq!(initial.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "korath");
    assert_eq!(env.origin_hits("korath"), 1);
    assert_eq!(env.origin_hits("solis"), 0);

    let seek = env.get_xtream_live_with_range(env.group_vid, "bytes=1000-").await;
    assert!(seek.status().is_success());
    assert_eq!(env.bound_member_input("viewer").await, "korath");
    assert_eq!(env.origin_hits("korath"), 2);
    assert_eq!(env.origin_hits("solis"), 0);
}

#[tokio::test]
async fn ts_reconnect_stays_on_member_unless_circuit_open() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).with_qos("korath", 2, 95).build().await;
    let first = env.get_xtream_live(env.group_vid).await;
    assert_eq!(first.status(), StatusCode::OK);
    drop(first);

    // reconnect within session TTL stays on korath
    let second = env.get_xtream_live(env.group_vid).await;
    assert_eq!(second.status(), StatusCode::OK);
    drop(second);
    assert_eq!((env.origin_hits("korath"), env.origin_hits("solis")), (2, 0));
    assert_eq!(env.bound_member_input("viewer").await, "korath");

    // Open circuit on korath -> sticky binding is broken by circuit breaker, fails over to solis
    env.open_circuit("korath");
    let third = env.get_xtream_live(env.group_vid).await;
    assert_eq!(third.status(), StatusCode::OK);
    drop(third);
    assert_eq!(env.origin_hits("korath"), 2);
    assert_eq!(env.origin_hits("solis"), 1);
    assert_eq!(env.bound_member_input("viewer").await, "solis");
}

#[tokio::test]
async fn binding_survives_group_removal_until_stream_end() {
    // The solis origin keeps streaming, so the running stream stays on solis after the removal.
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .origin_mode("solis", FakeOriginMode::TsStream(member_ts(0x100, 4)))
        .build()
        .await;
    let response = env.get_xtream_live(env.group_vid).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "solis");
    assert!(env.active_session_vids("viewer").await.contains(&env.group_vid));

    let mut body = response.into_body().into_data_stream();

    // Republish target storage with groups removed while stream is actively running
    env.republish_without_groups().await;

    // Running stream body continues delivering bytes despite group removal from storage
    let chunk = body.next().await.expect("stream continues").expect("bytes");
    assert!(!chunk.is_empty());
    assert_eq!(env.bound_member_input("viewer").await, "solis");

    // New request for the removed group VID sees new state and does not panic (returns 502 Bad Gateway / channel unavailable)
    let after = env.get_xtream_live(env.group_vid).await;
    assert_ne!(after.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(after.status(), StatusCode::BAD_GATEWAY);

    // After body finishes/is dropped, active session lease cleans up
    drop(body);
}

#[tokio::test]
async fn manual_switch_reconnect_on_new_port_stays_on_chosen_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .origin_mode("solis", FakeOriginMode::TsStream(member_ts(SOLIS_PID, 20)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 20)))
        .build()
        .await;
    disable_burst(&env);
    let first = env.get_xtream_live_from(env.group_vid, 12345).await;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "solis");

    manual_switch(&env, first, "korath").await.expect("manual switch");
    assert_eq!(env.bound_member_input("viewer").await, "korath");
    assert_eq!(preference(&env).await, Some(env.member_vid("korath")));

    let second = env.get_xtream_live_from(env.group_vid, 12346).await;
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "korath");
    drop(second);
}

#[tokio::test]
async fn manual_switch_m3u_reconnect_on_new_port_stays_on_chosen_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .origin_mode("solis", FakeOriginMode::TsStream(member_ts(SOLIS_PID, 20)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 20)))
        .build()
        .await;
    disable_burst(&env);
    let first = env.get_m3u_live_from(env.group_vid, 12345).await;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "solis");

    manual_switch(&env, first, "korath").await.expect("manual switch");
    assert_eq!(env.bound_member_input("viewer").await, "korath");
    assert_eq!(preference(&env).await, Some(env.member_vid("korath")));

    let korath_hits_before = env.origin_hits("korath");
    let solis_hits_before = env.origin_hits("solis");
    let second = env.get_m3u_live_from(env.group_vid, 12346).await;
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(env.origin_hits("korath"), korath_hits_before + 1, "M3U reconnect must hit korath");
    assert_eq!(env.origin_hits("solis"), solis_hits_before, "M3U reconnect must not fall back to solis");
    drop(second);
}

#[tokio::test]
async fn automatic_failover_clears_manual_switch_preference() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_failover(shared::model::FailoverGroupRuntimeConfig {
            no_data_timeout_secs: 1,
            max_outage_secs: 20,
            ..shared::model::FailoverGroupRuntimeConfig::default()
        })
        .origin_mode("solis", FakeOriginMode::TsStream(member_ts(SOLIS_PID, 20)))
        .origin_mode("korath", FakeOriginMode::TsThenStall(member_ts(KORATH_PID, 20)))
        .build()
        .await;
    disable_burst(&env);
    let first = env.get_xtream_live_from(env.group_vid, 12345).await;
    assert_eq!(first.status(), StatusCode::OK);

    // Manual switch to korath, then keep draining: korath stalls and the
    // runtime switches back to solis automatically.
    let streams = env.app_state.active_users.active_streams().await;
    let stream = streams.first().expect("active stream");
    let registry = Arc::clone(&env.app_state.failover_switch_registry);
    let (stream_uid, is_shared, target_id) = (stream.uid, stream.channel.shared, stream.channel.target_id);
    let group_vid = stream.channel.group_virtual_id.unwrap_or(stream.channel.virtual_id);
    let korath_vid = env.member_vid("korath");
    let switch = tokio::spawn(async move {
        registry.switch_stream(stream_uid, is_shared, target_id, group_vid, korath_vid).await.map_err(|e| e.to_string())
    });
    let mut body = first.into_body().into_data_stream();
    let settled = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if switch.is_finished() && env.bound_member_input("viewer").await == "solis" {
                // Automatic switch back happened after the manual one.
                if preference(&env).await.is_none() {
                    break true;
                }
            }
            match tokio::time::timeout(Duration::from_millis(200), body.next()).await {
                Ok(Some(Ok(_))) | Err(_) => {}
                Ok(Some(Err(_)) | None) => break false,
            }
        }
    })
    .await
    .expect("drain");
    assert!(settled, "automatic failover back to solis clears the preference");
    let switch_result = switch.await.expect("manual switch task completed");
    assert!(switch_result.is_ok(), "manual switch to korath must succeed before automatic failover: {switch_result:?}");
    drop(body);
    assert_eq!(preference(&env).await, None);

    let second = env.get_xtream_live_from(env.group_vid, 12347).await;
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "solis");
    drop(second);
}

#[tokio::test]
async fn circuit_open_on_preferred_member_clears_stale_preference() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .origin_mode("solis", FakeOriginMode::TsStream(member_ts(SOLIS_PID, 20)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 20)))
        .build()
        .await;
    disable_burst(&env);
    let first = env.get_xtream_live_from(env.group_vid, 12345).await;
    assert_eq!(first.status(), StatusCode::OK);
    manual_switch(&env, first, "korath").await.expect("manual switch");
    assert_eq!(preference(&env).await, Some(env.member_vid("korath")));

    env.open_circuit("korath");
    let korath_hits_before = env.origin_hits("korath");
    let solis_hits_before = env.origin_hits("solis");
    let second = env.get_xtream_live_from(env.group_vid, 12346).await;
    assert_eq!(second.status(), StatusCode::OK);
    // The circuit-open member is not opened again; solis serves the reconnect.
    assert_eq!(env.origin_hits("korath"), korath_hits_before);
    assert_eq!(env.origin_hits("solis"), solis_hits_before + 1);
    assert_eq!(preference(&env).await, None);
    drop(second);
}

#[tokio::test]
async fn failed_manual_switch_restores_and_records_no_preference() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .origin_mode("solis", FakeOriginMode::TsStream(member_ts(SOLIS_PID, 20)))
        .origin_mode("korath", FakeOriginMode::Status(500))
        .build()
        .await;
    disable_burst(&env);
    let first = env.get_xtream_live_from(env.group_vid, 12345).await;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "solis");

    let result = manual_switch(&env, first, "korath").await;
    assert!(result.is_err(), "switch to a failing member fails: {result:?}");
    assert_eq!(preference(&env).await, None);
}

#[tokio::test]
async fn kick_clears_manual_switch_preference() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .origin_mode("solis", FakeOriginMode::TsStream(member_ts(SOLIS_PID, 20)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 20)))
        .build()
        .await;
    disable_burst(&env);
    let first = env.get_xtream_live_from(env.group_vid, 12345).await;
    assert_eq!(first.status(), StatusCode::OK);
    manual_switch(&env, first, "korath").await.expect("manual switch");
    assert_eq!(preference(&env).await, Some(env.member_vid("korath")));

    // Record the preference again for a stream row that kick can act on: the
    // running stream ended with the switch drain, so kick a fresh stream.
    let second = env.get_xtream_live_from(env.group_vid, 12346).await;
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "korath");
    let streams = env.app_state.active_users.active_streams().await;
    let stream =
        streams.iter().find(|stream| stream.addr.port() == 12346).expect("stream on the reconnect port").clone();
    let _close_rx = env.app_state.connection_manager.register_close_socket(stream.addr);
    let kicked =
        crate::api::api_utils::kick_stream(&env.app_state, &stream, 0, shared::model::StreamEndedReason::Stopped).await;
    assert!(kicked, "active socket stream must be kicked");
    assert_eq!(preference(&env).await, None);
    drop(second);

    let korath_hits_before = env.origin_hits("korath");
    let solis_hits_before = env.origin_hits("solis");
    let third = env.get_xtream_live_from(env.group_vid, 12348).await;
    assert_eq!(third.status(), StatusCode::OK);
    assert_eq!(env.origin_hits("korath"), korath_hits_before);
    assert_eq!(env.origin_hits("solis"), solis_hits_before + 1);
    drop(third);
}

#[tokio::test]
async fn stale_kick_does_not_clear_manual_switch_preference() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .origin_mode("solis", FakeOriginMode::TsStream(member_ts(SOLIS_PID, 20)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 20)))
        .build()
        .await;
    disable_burst(&env);
    let first = env.get_xtream_live_from(env.group_vid, 12345).await;
    assert_eq!(first.status(), StatusCode::OK);
    manual_switch(&env, first, "korath").await.expect("manual switch");
    assert_eq!(preference(&env).await, Some(env.member_vid("korath")));

    let second = env.get_xtream_live_from(env.group_vid, 12346).await;
    assert_eq!(second.status(), StatusCode::OK);
    let streams = env.app_state.active_users.active_streams().await;
    let mut stale =
        streams.iter().find(|stream| stream.addr.port() == 12346).expect("stream on the reconnect port").clone();
    stale.addr = std::net::SocketAddr::from(([127, 0, 0, 1], 59999));
    stale.session_token = Some("tok-stale-kick".to_string());
    let kicked =
        crate::api::api_utils::kick_stream(&env.app_state, &stale, 0, shared::model::StreamEndedReason::Stopped).await;
    assert!(!kicked, "a stale stream row kicks nothing");
    assert_eq!(preference(&env).await, Some(env.member_vid("korath")));
    drop(second);
}

#[tokio::test]
async fn direct_member_request_does_not_clear_manual_switch_preference() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .origin_mode("solis", FakeOriginMode::TsStream(member_ts(SOLIS_PID, 20)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 20)))
        .build()
        .await;
    disable_burst(&env);
    let first = env.get_xtream_live_from(env.group_vid, 12345).await;
    assert_eq!(first.status(), StatusCode::OK);
    manual_switch(&env, first, "korath").await.expect("manual switch");
    assert_eq!(preference(&env).await, Some(env.member_vid("korath")));

    let direct = env.get_xtream_live_from(env.member_vid("solis"), 12346).await;
    assert_eq!(direct.status(), StatusCode::OK);
    assert_eq!(preference(&env).await, Some(env.member_vid("korath")));
    drop(direct);
}

#[tokio::test]
async fn concurrent_stale_open_does_not_clear_newer_manual_switch_preference() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let entered = Arc::new(tokio::sync::Notify::new());
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .origin_mode(
            "solis",
            FakeOriginMode::GatedTsStream {
                bytes: member_ts(SOLIS_PID, 20),
                gate: Arc::clone(&gate),
                entered: Arc::clone(&entered),
            },
        )
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 20)))
        .build()
        .await;
    disable_burst(&env);

    // Open socket 1 on solis and let it proceed.
    let router1 = env.router.clone();
    let group_vid = env.group_vid;
    let first_task = tokio::spawn(async move {
        let mut req = axum::http::Request::builder()
            .uri(format!("/live/viewer/secret/{group_vid}.ts"))
            .body(axum::body::Body::empty())
            .expect("request builder");
        req.extensions_mut().insert(axum::extract::ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 12345))));
        tower::ServiceExt::oneshot(router1, req).await.expect("endpoint response")
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified()).await.expect("socket 1 entered solis");
    gate.notify_one();
    let first = first_task.await.expect("socket 1 task");
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "solis");

    // Start socket 2 with prefer=None and pause it inside solis open.
    let router2 = env.router.clone();
    let second_task = tokio::spawn(async move {
        let mut req = axum::http::Request::builder()
            .uri(format!("/live/viewer/secret/{group_vid}.ts"))
            .body(axum::body::Body::empty())
            .expect("request builder");
        req.extensions_mut().insert(axum::extract::ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 12346))));
        tower::ServiceExt::oneshot(router2, req).await.expect("endpoint response")
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified()).await.expect("socket 2 entered solis");

    // While socket 2 is paused, manually switch socket 1 to korath.
    manual_switch(&env, first, "korath").await.expect("manual switch");
    assert_eq!(preference(&env).await, Some(env.member_vid("korath")));

    // Resume socket 2: its stale solis open must not clear the korath preference.
    gate.notify_one();
    let second = second_task.await.expect("socket 2 task");
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(preference(&env).await, Some(env.member_vid("korath")));
    drop(second);

    let korath_hits_before = env.origin_hits("korath");
    let solis_hits_before = env.origin_hits("solis");
    let third = env.get_xtream_live_from(env.group_vid, 12347).await;
    assert_eq!(third.status(), StatusCode::OK);
    assert_eq!(env.origin_hits("korath"), korath_hits_before + 1, "reconnect must stay on korath");
    assert_eq!(env.origin_hits("solis"), solis_hits_before, "reconnect must not fall back to solis");
    drop(third);
}

#[tokio::test]
async fn head_and_repeated_reads_do_not_consume_preference() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .origin_mode("solis", FakeOriginMode::TsStream(member_ts(SOLIS_PID, 20)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 20)))
        .build()
        .await;
    disable_burst(&env);
    let first = env.get_xtream_live_from(env.group_vid, 12345).await;
    assert_eq!(first.status(), StatusCode::OK);
    manual_switch(&env, first, "korath").await.expect("manual switch");

    for _ in 0..3 {
        assert_eq!(preference(&env).await, Some(env.member_vid("korath")));
    }
    // A HEAD probe on the live entry must not consume the preference either.
    let mut req = axum::http::Request::builder()
        .method(axum::http::Method::HEAD)
        .uri(format!("/live/viewer/secret/{}.ts", env.group_vid))
        .body(axum::body::Body::empty())
        .expect("request builder");
    req.extensions_mut().insert(axum::extract::ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 12346))));
    let head = tower::ServiceExt::oneshot(env.router.clone(), req).await.expect("endpoint response");
    let _ = head.status();
    assert_eq!(preference(&env).await, Some(env.member_vid("korath")));

    let second = env.get_xtream_live_from(env.group_vid, 12346).await;
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(env.bound_member_input("viewer").await, "korath");
    drop(second);
}
