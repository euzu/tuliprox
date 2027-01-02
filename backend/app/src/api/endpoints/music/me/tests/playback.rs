use super::*;

#[tokio::test]
async fn write_actions_change_state_once_and_show_through_the_gets() {
    let env = setup_env().await;
    let ids = &env.ids;
    let alpha_play_count = |body: &serde_json::Value| {
        body["items"].as_array().expect("items").iter().find(|item| item["id"] == ids.alpha).expect("alpha")
            ["play_count"]
            .as_u64()
            .expect("play count")
    };
    let (_, songs) = get(&env.state, &env.alice, "/api/v1/me/music/songs").await;
    assert_eq!(alpha_play_count(&songs), 4, "seeded alpha plays");

    let (status, body) =
        call_jwt(&env.state, &env.alice, "PUT", &format!("/api/v1/me/music/star/track/{}", ids.alpha), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "id": ids.alpha, "kind": "track", "starred": true }));
    let (_, songs) = get(&env.state, &env.alice, "/api/v1/me/music/songs").await;
    let alpha_item =
        songs["items"].as_array().expect("items").iter().find(|item| item["id"] == ids.alpha).expect("alpha").clone();
    assert_eq!(alpha_item["starred"], true, "star visible through the song list");

    let (status, _) =
        call_jwt(&env.state, &env.alice, "PUT", &format!("/api/v1/me/music/star/album/{}", ids.abbey_album), None)
            .await;
    assert_eq!(status, StatusCode::OK);
    let (status, album) = get(&env.state, &env.alice, &format!("/api/v1/me/music/albums/{}", ids.abbey_album)).await;
    assert_eq!(status, StatusCode::OK, "{album}");
    assert_eq!(album["album"]["starred"], true, "album star visible");

    let (status, _) =
        call_jwt(&env.state, &env.alice, "PUT", &format!("/api/v1/me/music/star/artist/{}", ids.beta_artist), None)
            .await;
    assert_eq!(status, StatusCode::OK);
    let (status, artist) = get(&env.state, &env.alice, &format!("/api/v1/me/music/artists/{}", ids.beta_artist)).await;
    assert_eq!(status, StatusCode::OK, "{artist}");
    assert_eq!(artist["artist"]["starred"], true, "artist star visible");

    let (status, body) =
        call_jwt(&env.state, &env.alice, "PUT", &format!("/api/v1/me/music/star/bogus/{}", ids.alpha), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "invalid_kind" }));
    let (status, body) = call_jwt(&env.state, &env.alice, "PUT", "/api/v1/me/music/star/track/tr-nope", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "not_found" }));

    let (status, body) =
        call_jwt(&env.state, &env.alice, "DELETE", &format!("/api/v1/me/music/star/track/{}", ids.alpha), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "id": ids.alpha, "kind": "track", "starred": false }));

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "PUT",
        &format!("/api/v1/me/music/rating/{}", ids.zulu),
        Some(serde_json::json!({ "rating": 3 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "id": ids.zulu, "rating": 3 }));
    let (_, songs) = get(&env.state, &env.alice, "/api/v1/me/music/songs").await;
    let zulu_item =
        songs["items"].as_array().expect("items").iter().find(|item| item["id"] == ids.zulu).expect("zulu").clone();
    assert_eq!(zulu_item["rating"], 3, "rating visible through the song list");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "PUT",
        &format!("/api/v1/me/music/rating/{}", ids.zulu),
        Some(serde_json::json!({ "rating": 6 })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "invalid_rating" }));
    let (status, _) = call_jwt(
        &env.state,
        &env.alice,
        "PUT",
        "/api/v1/me/music/rating/tr-nope",
        Some(serde_json::json!({ "rating": 3 })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "rating an invisible track");

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists",
        Some(serde_json::json!({ "name": "New List", "track_ids": [ids.alpha, ids.zulu] })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["name"], "New List");
    assert_eq!(body["song_count"], 2);
    assert!(body.get("items").is_none(), "the create answer carries no track page: {body}");
    let playlist_id = body["id"].as_str().expect("playlist id").to_string();
    let (status, detail) = get(&env.state, &env.alice, &format!("/api/v1/me/music/playlists/{playlist_id}")).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(titles(detail["items"].as_array().expect("tracks")), vec!["Alpha Song", "Zulu Song"]);

    let (status, _) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists",
        Some(serde_json::json!({ "name": "Bad", "track_ids": [ids.other] })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "invisible track rejects the create");
    let (status, list) = get(&env.state, &env.alice, "/api/v1/me/music/playlists").await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["total"], 4, "the rejected create stored nothing");

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/playlists/{playlist_id}/ops"),
        Some(serde_json::json!({
            "ops": [
                { "op": "rename", "name": "Renamed" },
                { "op": "set_public", "public": true },
                { "op": "append", "track_ids": [ids.middle] },
                { "op": "remove_at", "positions": [0, 1] },
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "Renamed");
    assert_eq!(body["public"], true);
    assert_eq!(body["song_count"], 1);
    assert!(body.get("tracks").is_none(), "the ops answer carries no track list: {body}");
    assert!(body.get("items").is_none(), "the ops answer carries no item list: {body}");
    let (_, detail) = get(&env.state, &env.alice, &format!("/api/v1/me/music/playlists/{playlist_id}")).await;
    assert_eq!(titles(detail["items"].as_array().expect("tracks")), vec!["Middle Song"]);

    let (status, body) = call_jwt(
        &env.state,
        &env.mallory,
        "POST",
        &format!("/api/v1/me/music/playlists/{playlist_id}/ops"),
        Some(serde_json::json!({ "ops": [{ "op": "rename", "name": "Hacked" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "non-owner edit: {body}");
    assert_eq!(body, serde_json::json!({ "error": "forbidden" }));
    let (_, detail) = get(&env.state, &env.alice, &format!("/api/v1/me/music/playlists/{playlist_id}")).await;
    assert_eq!(detail["name"], "Renamed", "the foreign edit changed nothing");

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/playlists/{playlist_id}/ops"),
        Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.zulu] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["song_count"], 2);
    assert!(body.get("tracks").is_none(), "the ops answer carries no track list: {body}");
    assert!(body.get("items").is_none(), "the ops answer carries no item list: {body}");
    let (status, _) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/playlists/{playlist_id}/ops"),
        Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.other] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "appending an invisible track");
    let (_, detail) = get(&env.state, &env.alice, &format!("/api/v1/me/music/playlists/{playlist_id}")).await;
    assert_eq!(titles(detail["items"].as_array().expect("tracks")), vec!["Middle Song", "Zulu Song"]);

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({
            "position_version": 0,
            "ops": [{ "op": "play", "track_ids": [ids.alpha, ids.zulu], "start_index": 1 }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 1, "created_entry_ids": [1, 2], "position_version": 1 }));
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "PUT",
        "/api/v1/me/music/queue/position",
        Some(serde_json::json!({ "revision": 1, "entry_id": 2, "position_ms": 42000, "position_version": 1 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 1, "entry_id": 2, "position_ms": 42000, "position_version": 2 }));
    let expected_queue_ids = vec![ids.alpha.clone(), ids.zulu.clone()];
    let expected_titles = vec!["Alpha Song".to_string(), "Zulu Song".to_string()];
    let assert_queue = |queue: &serde_json::Value| {
        let entries = queue["entries"].as_array().expect("queue entries");
        let tracks: Vec<serde_json::Value> = entries.iter().map(|entry| entry["track"].clone()).collect();
        assert_eq!(queue["revision"], 1);
        assert_eq!(queue["total"], 2);
        assert_eq!(queue["current_entry_id"], 2);
        assert_eq!(item_ids(&serde_json::json!({ "items": tracks })), expected_queue_ids);
        assert_eq!(titles(&tracks), expected_titles);
        assert_eq!(entries[0]["entry_id"], 1);
        assert_eq!(entries[1]["entry_id"], 2);
        assert_eq!(queue["current_index"], 1);
        assert_eq!(queue["position_ms"], 42000);
        assert!(tracks[0]["cover_url"].is_null(), "queue tracks carry cover_url: {queue}");
        assert!(queue.get("track_ids").is_none(), "queue answers entries, not ids: {queue}");
    };
    let (status, queue) = get(&env.state, &env.alice, "/api/v1/me/music/queue").await;
    assert_eq!(status, StatusCode::OK, "{queue}");
    assert_queue(&queue);
    let (status, _) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [{ "op": "play", "track_ids": [ids.alpha], "start_index": 5 }] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "start index out of range");
    let (status, _) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.other] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "queue with an invisible track");
    let (_, queue) = get(&env.state, &env.alice, "/api/v1/me/music/queue").await;
    assert_queue(&queue);
    assert_eq!(queue["current_index"], 1, "rejected queue edits stored nothing");

    let before = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    let recent_before = before.recent_plays.len();
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
        Some(serde_json::json!({ "time_ms": 1234 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["playback_id"].as_str().is_some_and(|id| id.starts_with("web-")),
        "a client without an attempt gets one minted: {body}"
    );
    let after_now = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(after_now.recent_plays.len(), recent_before, "now playing counts no play");

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
        Some(serde_json::json!({ "time_ms": 5000 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(after.recent_plays.len(), recent_before + 1, "scrobble appends exactly one play");
    assert_eq!(
        after.recent_plays.first(),
        Some(&(ids.alpha.clone(), 5000)),
        "a backdated play sorts by its time, not its arrival"
    );
    let (_, songs) = get(&env.state, &env.alice, "/api/v1/me/music/songs").await;
    assert_eq!(alpha_play_count(&songs), 5, "scrobble counts one play");

    let (status, _) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/scrobble/{}", ids.other),
        Some(serde_json::json!({ "time_ms": 5000 })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "scrobble outside the target");
    let (status, _) =
        call_jwt(&env.state, &env.alice, "POST", "/api/v1/me/music/now-playing/tr-nope", Some(serde_json::json!({})))
            .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "now playing an unknown track");

    let (status, _) =
        call_jwt(&env.state, &env.alice, "DELETE", &format!("/api/v1/me/music/playlists/{playlist_id}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = get(&env.state, &env.alice, &format!("/api/v1/me/music/playlists/{playlist_id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "deleted playlist: {body}");
}

#[tokio::test]
async fn web_scrobble_without_a_now_playing_report_counts_no_play() {
    let env = setup_env().await;
    let ids = &env.ids;
    let before = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    let recent_before = before.recent_plays.len();
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
        Some(serde_json::json!({ "time_ms": 5000 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "a dropped report still answers ok");
    assert_eq!(body, serde_json::json!({ "recorded": false }), "a dropped report answers recorded false");
    let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(after.recent_plays.len(), recent_before, "no now-playing evidence, no counted play");
    assert_eq!(after.plays.get(&ids.alpha).map(|stat| stat.count), before.plays.get(&ids.alpha).map(|stat| stat.count));

    let (status, _) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
        Some(serde_json::json!({ "time_ms": 6000 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({ "recorded": true }), "the evidenced scrobble answers recorded true");
    let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(after.recent_plays.len(), recent_before + 1, "the evidenced scrobble counts");
}

#[tokio::test]
async fn web_reports_over_the_minute_bound_are_dropped() {
    let env = setup_env().await;
    let ids = &env.ids;
    for _ in 0..60 {
        let (status, _) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
            Some(serde_json::json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    let before = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
        Some(serde_json::json!({ "time_ms": 7000 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "a rate-dropped report still answers ok");
    assert_eq!(body, serde_json::json!({ "recorded": false }), "a rate-dropped report answers recorded false");
    let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(after.recent_plays.len(), before.recent_plays.len(), "the 61st report in a minute counts no play");
}

#[tokio::test]
async fn web_playback_attempts_stay_bound_per_tab() {
    let env = setup_env().await;
    let ids = &env.ids;
    let before = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    let recent_before = before.recent_plays.len();
    let (status, body_a) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
        Some(serde_json::json!({ "playback_id": "tab-a" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body_a}");
    assert_eq!(body_a["playback_id"], "tab-a");
    let (status, body_b) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/now-playing/{}", ids.zulu),
        Some(serde_json::json!({ "playback_id": "tab-b" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body_b}");
    assert_eq!(body_b["playback_id"], "tab-b");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
        Some(serde_json::json!({ "time_ms": 9000, "playback_id": "tab-a" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({ "recorded": true }), "the owning tab submission answers recorded true");
    let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(after.recent_plays.len(), recent_before + 1, "tab A submission counts after tab B started");
    assert_eq!(
        after.plays.get(&ids.alpha).map(|stat| stat.count),
        Some(before.plays.get(&ids.alpha).map_or(1, |stat| stat.count + 1))
    );
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
        Some(serde_json::json!({ "time_ms": 9100, "playback_id": "tab-b" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({ "recorded": false }), "another tab attempt answers recorded false");
    let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(after.recent_plays.len(), recent_before + 1, "a submission naming another tab attempt counts nothing");
}

#[tokio::test]
async fn web_now_playing_keeps_an_unnamed_rest_row_of_the_same_user() {
    let env = setup_env().await;
    let ids = &env.ids;
    let key = "music:alice-id";
    let epoch = env.state.subsonic_users.epoch(key);
    let now = now_ms();
    let rest_seq = env.state.subsonic_users.set_now_playing(crate::api::model::NowPlayingEntry {
        key: key.to_string(),
        username: "alice".to_string(),
        track_id: ids.alpha.clone(),
        client: String::new(),
        from_web: false,
        player_id: 0,
        started_ms: now,
        expires_at_ms: now + 600_000,
        epoch,
        report_seq: 0,
    });
    assert_ne!(rest_seq, 0, "the unnamed REST row is accepted");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/now-playing/{}", ids.zulu),
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let entries: Vec<(String, String)> = env
        .state
        .subsonic_users
        .now_playing_entries()
        .into_iter()
        .filter(|entry| entry.key == key)
        .map(|entry| (entry.client, entry.track_id))
        .collect();
    assert_eq!(
        entries,
        vec![(String::new(), ids.alpha.clone()), ("tuliprox-web".to_string(), ids.zulu.clone()),],
        "a Web start keeps its own row and does not replace the unnamed REST row"
    );
}

#[tokio::test]
async fn web_now_playing_keeps_a_rest_row_named_like_the_web_client() {
    let env = setup_env().await;
    let ids = &env.ids;
    let key = "music:alice-id";
    let epoch = env.state.subsonic_users.epoch(key);
    let now = now_ms();
    let rest_seq = env.state.subsonic_users.set_now_playing(crate::api::model::NowPlayingEntry {
        key: key.to_string(),
        username: "alice".to_string(),
        track_id: ids.alpha.clone(),
        client: "tuliprox-web".to_string(),
        from_web: false,
        player_id: 0,
        started_ms: now,
        expires_at_ms: now + 600_000,
        epoch,
        report_seq: 0,
    });
    assert_ne!(rest_seq, 0, "the REST row named like the Web client is accepted");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/now-playing/{}", ids.zulu),
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let entries: Vec<(String, String)> = env
        .state
        .subsonic_users
        .now_playing_entries()
        .into_iter()
        .filter(|entry| entry.key == key)
        .map(|entry| (entry.client, entry.track_id))
        .collect();
    assert_eq!(
        entries,
        vec![("tuliprox-web".to_string(), ids.alpha.clone()), ("tuliprox-web".to_string(), ids.zulu.clone()),],
        "a Web start keeps its own row beside a REST row with the same client name"
    );
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let entries: Vec<(String, String)> = env
        .state
        .subsonic_users
        .now_playing_entries()
        .into_iter()
        .filter(|entry| entry.key == key)
        .map(|entry| (entry.client, entry.track_id))
        .collect();
    assert_eq!(
        entries,
        vec![("tuliprox-web".to_string(), ids.alpha.clone()), ("tuliprox-web".to_string(), ids.alpha.clone()),],
        "a second Web start replaces only the Web row and keeps the REST row"
    );
}

/// Records every forwarded scrobble event, so tests can count
/// the provider reports one Web submission enqueues.
struct RecordingScrobbleHook {
    events: Arc<std::sync::Mutex<Vec<crate::api::model::ScrobbleEvent>>>,
}

impl crate::api::model::ScrobbleHook for RecordingScrobbleHook {
    fn on_scrobble(&self, event: &crate::api::model::ScrobbleEvent) {
        self.events.lock().expect("hook lock").push(event.clone());
    }
}

#[tokio::test]
async fn web_scrobble_retry_with_the_same_playback_id_records_once() {
    let env = setup_env().await;
    let ids = &env.ids;
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    env.state.subsonic_users.set_scrobble_hook(Some(Arc::new(RecordingScrobbleHook { events: Arc::clone(&events) })));
    let before = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    let recent_before = before.recent_plays.len();
    let alpha_before = before.plays.get(&ids.alpha).map_or(0, |stat| stat.count);

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
        Some(serde_json::json!({ "playback_id": "retry-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["playback_id"], "retry-1");

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
        Some(serde_json::json!({ "time_ms": 9000, "playback_id": "retry-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({ "recorded": true }), "the first submission records");

    // A retry after a lost response names the same attempt: it
    // answers recorded true again without counting or
    // forwarding a second play.
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
        Some(serde_json::json!({ "time_ms": 9100, "playback_id": "retry-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({ "recorded": true }), "the retry answers recorded true");

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/scrobble/{}", ids.zulu),
        Some(serde_json::json!({ "time_ms": 9200, "playback_id": "retry-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({ "recorded": false }), "the consumed attempt binds to its track");

    let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(after.recent_plays.len(), recent_before + 1, "two submissions count one play");
    assert_eq!(after.plays.get(&ids.alpha).map_or(0, |stat| stat.count), alpha_before + 1);
    // The now-playing note also forwards once (submission
    // false); the submission forwards must number exactly one.
    let recorded = events.lock().expect("hook lock").clone();
    let submissions: Vec<_> = recorded.iter().filter(|event| event.submission).collect();
    assert_eq!(submissions.len(), 1, "the retry enqueues no second provider report: {recorded:?}");
    assert_eq!(submissions[0].track_id, ids.alpha);
    assert_eq!(submissions[0].played_at_ms, 9000);
}

#[tokio::test]
async fn web_scrobble_retry_after_evidence_expiry_stays_recorded() {
    let env = setup_env().await;
    let ids = &env.ids;
    let before = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    let alpha_before = before.plays.get(&ids.alpha).map_or(0, |stat| stat.count);
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
        Some(serde_json::json!({ "playback_id": "expire-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
        Some(serde_json::json!({ "time_ms": 9000, "playback_id": "expire-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({ "recorded": true }), "the first submission records");
    // Expire the live evidence: a retry after the window still
    // answers recorded and counts nothing again, because the
    // playback id landed with the recorded play.
    env.state.subsonic_users.register_web_playback(
        "music:alice-id",
        &ids.alpha,
        Some("expire-1"),
        Some(0),
        now_ms() - 120_000,
    );
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
        Some(serde_json::json!({ "time_ms": 9100, "playback_id": "expire-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({ "recorded": true }), "the expired-evidence retry stays recorded");
    let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(after.plays.get(&ids.alpha).map_or(0, |stat| stat.count), alpha_before + 1, "one play counted");
}

#[tokio::test]
async fn playback_refresh_renews_evidence_without_publishing_now_playing() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
        Some(serde_json::json!({ "playback_id": "refresh-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/now-playing/{}", ids.zulu),
        Some(serde_json::json!({ "playback_id": "refresh-2" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playback/refresh",
        Some(serde_json::json!({ "playback_id": "refresh-1", "track_id": ids.alpha })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "playback_id": "refresh-1" }), "the refresh confirms its attempt");
    let entries = env.state.subsonic_users.now_playing_entries();
    assert_eq!(entries.len(), 1, "the refresh publishes no now playing row: {entries:?}");
    assert_eq!(entries[0].track_id, ids.zulu, "the current track stays now playing");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
        Some(serde_json::json!({ "time_ms": 9000, "playback_id": "refresh-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({ "recorded": true }), "the refreshed attempt still submits");
}

#[tokio::test]
async fn live_playback_id_stays_bound_to_its_track() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
        Some(serde_json::json!({ "playback_id": "bind-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["playback_id"], "bind-1");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/now-playing/{}", ids.zulu),
        Some(serde_json::json!({ "playback_id": "bind-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({}), "re-registering a live id for another track is rejected");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
        Some(serde_json::json!({ "time_ms": 9000, "playback_id": "bind-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({ "recorded": true }), "the original track still submits");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/scrobble/{}", ids.zulu),
        Some(serde_json::json!({ "time_ms": 9200, "playback_id": "bind-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({ "recorded": false }), "the id never binds the other track");
}

#[tokio::test]
async fn dropped_scrobble_submission_releases_its_claim() {
    let env = setup_env().await;
    let ids = &env.ids;
    write_catalog(&env.state, "empty", std::slice::from_ref(&ids.alpha));
    env.state.subsonic_users.register_web_playback("music:nora-id", &ids.alpha, Some("drop-1"), Some(100), now_ms());
    // Warm the state load, then park the first submission
    // between its claim and its commit. A second submission
    // must not claim the attempt while the first one parks.
    env.state.subsonic_users.snapshot("music:nora-id").await.expect("warm load");
    let hold = env.state.subsonic_users.arm_test_hold("music:nora-id", crate::api::model::TestGatePoint::BeforeCommit);
    // Keeps one receiver alive so the release below still
    // stores its value after the dropped request lets go of
    // its own receiver.
    let _release_keepalive = hold.subscribe_released();
    let state = Arc::clone(&env.state);
    let token = env.nora.clone();
    let uri = format!("/api/v1/me/music/scrobble/{}", ids.alpha);
    let dropped = tokio::spawn(async move {
        let request = Request::builder()
            .method("POST")
            .uri(uri)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .body(Body::from(serde_json::json!({ "time_ms": 9000, "playback_id": "drop-1" }).to_string()))
            .expect("request builds");
        let _ = router(&state).oneshot(request).await;
    });
    for _ in 0..5000 {
        if hold.entered_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(hold.entered_count(), 1, "the submission parks between claim and commit");
    assert_eq!(
        env.state
            .subsonic_users
            .admit_web_play_report_with_claim("music:nora-id", &ids.alpha, true, Some("drop-1"), now_ms(),)
            .0,
        WebPlayAdmission::Dropped,
        "no second submission claims the attempt while the first one parks"
    );
    dropped.abort();
    let _ = dropped.await;
    hold.release();
    let (status, body) = call_jwt(
        &env.state,
        &env.nora,
        "POST",
        &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
        Some(serde_json::json!({ "time_ms": 9100, "playback_id": "drop-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "recorded": true }), "the retry counts after the drop");
    let after = env.state.subsonic_users.snapshot("music:nora-id").await.expect("snapshot");
    assert_eq!(after.plays.get(&ids.alpha).map_or(0, |stat| stat.count), 1, "the dropped play counts once");
}

#[test]
fn playback_claim_guard_releases_on_drop_and_confirms_on_confirm() {
    let dir = TempDir::new().expect("temp dir");
    let storage_dir = dir.path().to_path_buf();
    let store = Arc::new(crate::api::model::SubsonicUserState::new(move || storage_dir.clone()));
    store.register_web_playback("music:alice", "song-1", Some("guard-1"), Some(100), 10_000);
    let (admission, claim_token) =
        store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 11_000);
    assert_eq!(admission, WebPlayAdmission::Admitted, "the first submission claims the attempt");
    assert_ne!(claim_token, 0, "admission returns its claim token");
    assert_eq!(
        store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 11_500).0,
        WebPlayAdmission::Dropped,
        "a concurrent duplicate drops while the claim is held"
    );
    // Dropping the guard without a confirm frees the claim.
    let guard =
        PlaybackClaimGuard::new(Arc::clone(&store), "music:alice", "song-1", "guard-1".to_string(), claim_token);
    drop(guard);
    let (admission, claim_token) =
        store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 12_000);
    assert_eq!(admission, WebPlayAdmission::Admitted, "the retry claims again after the drop");
    let guard =
        PlaybackClaimGuard::new(Arc::clone(&store), "music:alice", "song-1", "guard-1".to_string(), claim_token);
    guard.confirm();
    assert_eq!(
        store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 13_000).0,
        WebPlayAdmission::AlreadyRecorded,
        "a confirmed play answers recorded and never releases"
    );
}

#[test]
fn retiring_claim_guard_cannot_release_a_successor_claim() {
    let dir = TempDir::new().expect("temp dir");
    let storage_dir = dir.path().to_path_buf();
    let store = Arc::new(crate::api::model::SubsonicUserState::new(move || storage_dir.clone()));
    store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
    store.register_web_playback("music:alice", "song-1", Some("guard-1"), Some(100), 10_000);
    let (admission, retiring_token) =
        store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 11_000);
    assert_eq!(admission, WebPlayAdmission::Admitted, "the first submission claims the attempt");
    let retiring =
        PlaybackClaimGuard::new(Arc::clone(&store), "music:alice", "song-1", "guard-1".to_string(), retiring_token);
    // The key leaves and returns; the successor claims the same
    // track and playback id under the recreated account.
    store.seed_accounts_for_test(&[("bob", Some("bob"))]);
    store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
    store.register_web_playback("music:alice", "song-1", Some("guard-1"), Some(100), 12_000);
    let (admission, successor_token) =
        store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 12_500);
    assert_eq!(admission, WebPlayAdmission::Admitted, "the successor claims its own attempt");
    assert_ne!(successor_token, retiring_token, "each admission takes a fresh token");
    drop(retiring);
    assert_eq!(
        store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 13_000).0,
        WebPlayAdmission::Dropped,
        "the retiring guard leaves the successor claim held"
    );
    let successor =
        PlaybackClaimGuard::new(Arc::clone(&store), "music:alice", "song-1", "guard-1".to_string(), successor_token);
    successor.confirm();
    assert_eq!(
        store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 13_500).0,
        WebPlayAdmission::AlreadyRecorded,
        "the successor confirm records its claim exactly once"
    );
}

#[test]
fn delayed_guard_after_successor_claim_releases_nothing() {
    let dir = TempDir::new().expect("temp dir");
    let storage_dir = dir.path().to_path_buf();
    let store = Arc::new(crate::api::model::SubsonicUserState::new(move || storage_dir.clone()));
    store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
    store.register_web_playback("music:alice", "song-1", Some("guard-1"), Some(100), 10_000);
    let (admission, first_token) =
        store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 11_000);
    assert_eq!(admission, WebPlayAdmission::Admitted, "the first submission claims the attempt");
    assert_ne!(first_token, 0, "the first admission returns its token");
    // The key leaves and returns before the first request builds
    // its guard; the successor claims the same track and id.
    store.seed_accounts_for_test(&[("bob", Some("bob"))]);
    store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
    store.register_web_playback("music:alice", "song-1", Some("guard-1"), Some(100), 12_000);
    let (admission, successor_token) =
        store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 12_500);
    assert_eq!(admission, WebPlayAdmission::Admitted, "the successor claims its own attempt");
    assert_ne!(successor_token, 0);
    assert_ne!(successor_token, first_token, "the successor holds a different token");
    // The first request builds its guard only now, from the
    // token its own admission returned.
    let delayed =
        PlaybackClaimGuard::new(Arc::clone(&store), "music:alice", "song-1", "guard-1".to_string(), first_token);
    drop(delayed);
    assert_eq!(
        store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 13_000).0,
        WebPlayAdmission::Dropped,
        "the delayed guard leaves the successor claim held"
    );
}

#[tokio::test]
async fn overlong_playback_id_submission_uses_the_live_now_playing_row() {
    let env = setup_env().await;
    let ids = &env.ids;
    write_catalog(&env.state, "empty", std::slice::from_ref(&ids.alpha));
    let (status, body) = call_jwt(
        &env.state,
        &env.nora,
        "POST",
        &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["playback_id"].as_str().is_some_and(|id| id.starts_with("web-")),
        "now playing mints an attempt id: {body}"
    );
    let (status, body) = call_jwt(
        &env.state,
        &env.nora,
        "POST",
        &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
        Some(serde_json::json!({ "time_ms": 9000, "playback_id": "x".repeat(129) })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "recorded": true }), "an overlong id counts as unnamed and uses the live row");
    let after = env.state.subsonic_users.snapshot("music:nora-id").await.expect("snapshot");
    assert_eq!(after.plays.get(&ids.alpha).map_or(0, |stat| stat.count), 1, "the evidenced play counts once");
}
