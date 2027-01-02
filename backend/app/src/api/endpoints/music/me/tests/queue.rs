use super::*;

#[test]
fn queue_page_counts_visible_and_locates_current_without_collecting_all() {
    let mut tracks = Vec::new();
    for (index, title) in ["A", "B", "C", "D"].iter().enumerate() {
        let mut metadata = test_track(title, "Artist", "Album");
        metadata.duration_secs = Some(60);
        tracks.push(entry(&format!("/lib/Artist/Album/0{index} - {title}.mp3"), metadata));
    }
    let index = Arc::new(MusicIndex::build(
        &tracks,
        &[MusicScanDir {
            path: "/lib".to_string(),
            name: String::new(),
            content_type: LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        }],
        "The",
    ));
    let track_id = |title: &str| {
        index.tracks().iter().find(|track| track.title.as_ref() == title).expect("fixture track").id.to_string()
    };
    // B stays hidden for this view.
    let view = MusicView::build(
        Arc::clone(&index),
        Arc::new(TargetMusicSet::new([track_id("A"), track_id("C"), track_id("D")])),
    );
    let queue_entry = |order: u64, entry_id: u64, title: &str| crate::api::model::QueueEntryData {
        order,
        entry_id,
        track_id: track_id(title),
    };
    let queue = QueueData {
        entries: vec![
            queue_entry(10, 100, "A"),
            queue_entry(20, 200, "B"),
            queue_entry(30, 300, "C"),
            queue_entry(40, 400, "D"),
        ],
        current_entry_id: Some(300),
        ..QueueData::default()
    };
    let (total, current, offset, page) = queue_page(&view, &queue, 0, 1, true);
    assert_eq!(total, 3);
    assert_eq!(current, Some(1));
    assert_eq!(offset, 1);
    assert_eq!(page, vec![(300, Arc::from(track_id("C").as_str()))]);
    let (total, current, offset, page) = queue_page(&view, &queue, 0, 2, true);
    assert_eq!((total, current, offset), (3, Some(1), 0));
    assert_eq!(page, vec![(100, Arc::from(track_id("A").as_str())), (300, Arc::from(track_id("C").as_str()))]);
    let (_, _, _, page) = queue_page(&view, &queue, 5, 2, false);
    assert_eq!(page, Vec::<(u64, Arc<str>)>::new());
    let hidden_current = QueueData { current_entry_id: Some(200), ..queue.clone() };
    let (total, current, _, _) = queue_page(&view, &hidden_current, 0, 2, false);
    assert_eq!((total, current), (3, None), "a hidden current entry has no index");
}

#[tokio::test]
async fn queue_ops_apply_each_edit_in_order() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (alpha, zulu, middle) = (ids.alpha.clone(), ids.zulu.clone(), ids.middle.clone());
    let (abbey_one, abbey_two) = (ids.abbey_one.clone(), ids.abbey_two.clone());
    let snapshot = |env: &Env| {
        let state = env.state.clone();
        async move { state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot") }
    };
    let tracks_of = |data: &UserStateData| {
        data.play_queue.entries.iter().map(|entry| entry.track_id.clone()).collect::<Vec<String>>()
    };
    let entry_ids_of =
        |data: &UserStateData| data.play_queue.entries.iter().map(|entry| entry.entry_id).collect::<Vec<u64>>();

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [alpha, zulu] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 1, "created_entry_ids": [1, 2], "position_version": 0 }));

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [{ "op": "insert_after", "entry_id": 1, "track_ids": [middle] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 2, "created_entry_ids": [3], "position_version": 0 }));
    let data = snapshot(&env).await;
    assert_eq!(tracks_of(&data), vec![ids.alpha.clone(), ids.middle.clone(), ids.zulu.clone()]);
    assert_eq!(entry_ids_of(&data), vec![1, 3, 2]);

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [{ "op": "insert_after", "entry_id": null, "track_ids": [abbey_one] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 3, "created_entry_ids": [4], "position_version": 0 }));
    let data = snapshot(&env).await;
    assert_eq!(tracks_of(&data), vec![ids.abbey_one.clone(), ids.alpha.clone(), ids.middle.clone(), ids.zulu.clone()]);

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({
            "revision": 3, "position_version": 0,
            "ops": [{ "op": "set_current", "entry_id": 3, "position_ms": 7000 }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 4, "created_entry_ids": [], "position_version": 1 }));
    let data = snapshot(&env).await;
    assert_eq!(data.play_queue.current_entry_id, Some(3));
    assert_eq!(data.play_queue.position_ms, 7000);

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "revision": 4, "ops": [{ "op": "move", "entry_id": 2, "after": null }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 5, "created_entry_ids": [], "position_version": 1 }));
    let data = snapshot(&env).await;
    assert_eq!(tracks_of(&data), vec![ids.zulu.clone(), ids.abbey_one.clone(), ids.alpha.clone(), ids.middle.clone()]);
    assert_eq!(entry_ids_of(&data), vec![2, 4, 1, 3], "a move keeps the entry ids");
    assert_eq!(data.play_queue.current_entry_id, Some(3), "the current entry survives the move");

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [{ "op": "remove", "entry_ids": [4] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 6, "created_entry_ids": [], "position_version": 1 }));
    let data = snapshot(&env).await;
    assert_eq!(tracks_of(&data), vec![ids.zulu.clone(), ids.alpha.clone(), ids.middle.clone()]);
    assert_eq!(entry_ids_of(&data), vec![2, 1, 3]);

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({
            "position_version": 1,
            "ops": [{ "op": "play", "track_ids": [ids.alpha.clone(), abbey_two], "start_index": 1 }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 7, "created_entry_ids": [5, 6], "position_version": 2 }));
    let data = snapshot(&env).await;
    assert_eq!(tracks_of(&data), vec![ids.alpha.clone(), ids.abbey_two.clone()]);
    assert_eq!(data.play_queue.current_entry_id, Some(6));
    assert_eq!(data.play_queue.position_ms, 0);

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "position_version": 2, "ops": [{ "op": "clear" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 8, "created_entry_ids": [], "position_version": 3 }));
    let data = snapshot(&env).await;
    assert_eq!(data.play_queue.entries.len(), 0, "clear stored no entries");
    assert_eq!(data.play_queue.current_entry_id, None);
}

/// A stored queue with entry ids 1..n in the given order.
fn queue_of(track_ids: &[String], current: Option<u64>, position_ms: i64, revision: u64) -> QueueData {
    let mut queue = QueueData::default();
    for track_id in track_ids {
        queue.push_entry(track_id);
    }
    queue.current_entry_id = current;
    queue.position_ms = position_ms;
    queue.revision = revision;
    queue
}

async fn seed_queue(env: &Env, queue: QueueData) {
    env.state
        .subsonic_users
        .update("music:alice-id", |data| {
            data.replace_queue(queue);
            Ok(())
        })
        .await
        .expect("seed queue");
}

fn stored_tracks(data: &UserStateData) -> Vec<String> {
    data.play_queue.entries.iter().map(|entry| entry.track_id.clone()).collect()
}

fn stored_entry_ids(data: &UserStateData) -> Vec<u64> {
    data.play_queue.entries.iter().map(|entry| entry.entry_id).collect()
}

#[tokio::test]
async fn queue_ops_are_atomic_and_position_writes_never_bump_the_revision() {
    let env = setup_env().await;
    let ids = &env.ids;
    seed_queue(&env, queue_of(&[ids.alpha.clone(), ids.zulu.clone()], Some(1), 100, 3)).await;

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [
                { "op": "append", "track_ids": [ids.alpha] },
                { "op": "move", "entry_id": 99, "after": null }
            ] })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body,
        serde_json::json!({ "error": "queue_superseded", "position_version": 0 }),
        "the rejection body is exact"
    );
    let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(stored_tracks(&data), vec![ids.alpha.clone(), ids.zulu.clone()], "one bad op applies nothing");
    assert_eq!(stored_entry_ids(&data), vec![1, 2]);
    assert_eq!(data.play_queue.revision, 3);
    assert_eq!(data.play_queue.position_ms, 100);
    assert_eq!(data.play_queue.current_entry_id, Some(1));

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.other] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "not_found" }));
    let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(stored_tracks(&data), vec![ids.alpha.clone(), ids.zulu.clone()], "the rejected append stored nothing");

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "PUT",
        "/api/v1/me/music/queue/position",
        Some(serde_json::json!({ "revision": 2, "entry_id": 1, "position_ms": 5 })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body,
        serde_json::json!({ "error": "queue_superseded", "position_version": 0 }),
        "a stale position body is exact"
    );

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "PUT",
        "/api/v1/me/music/queue/position",
        Some(serde_json::json!({ "revision": 3, "entry_id": 99, "position_ms": 5 })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body,
        serde_json::json!({ "error": "queue_superseded", "position_version": 0 }),
        "an unknown entry body is exact"
    );

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "PUT",
        "/api/v1/me/music/queue/position",
        Some(serde_json::json!({ "revision": 3, "entry_id": 2, "position_ms": 42000 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 3, "entry_id": 2, "position_ms": 42000, "position_version": 1 }));
    let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(data.play_queue.revision, 3, "a position write never bumps the revision");
    assert_eq!(data.play_queue.position_version, 1, "a position write bumps only the position version");
    assert_eq!(data.play_queue.current_entry_id, Some(2));
    assert_eq!(data.play_queue.position_ms, 42000);

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "revision": 2, "ops": [{ "op": "set_current", "entry_id": 1, "position_ms": 0 }] })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body,
        serde_json::json!({ "error": "queue_superseded", "position_version": 1 }),
        "a stale set_current body is exact"
    );
    let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(data.play_queue.position_ms, 42000, "the rejected set_current stored nothing");
    assert_eq!(data.play_queue.current_entry_id, Some(2));
}

#[tokio::test]
async fn queue_edits_leave_hidden_entries_until_clear_or_play() {
    let env = setup_env().await;
    let ids = &env.ids;
    let seed = || queue_of(&[ids.alpha.clone(), ids.other.clone(), ids.zulu.clone()], Some(3), 500, 4);
    seed_queue(&env, seed()).await;

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.middle] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 5, "created_entry_ids": [4], "position_version": 0 }));
    let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(
        stored_tracks(&data),
        vec![ids.alpha.clone(), ids.other.clone(), ids.zulu.clone(), ids.middle.clone()],
        "the hidden entry keeps its slot and id"
    );
    assert_eq!(stored_entry_ids(&data), vec![1, 2, 3, 4]);

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [{ "op": "remove", "entry_ids": [1] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(stored_tracks(&data), vec![ids.other.clone(), ids.zulu.clone(), ids.middle.clone()]);
    assert_eq!(stored_entry_ids(&data), vec![2, 3, 4], "removing a visible entry leaves the hidden one untouched");

    let (status, _) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [{ "op": "move", "entry_id": 4, "after": 2 }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(stored_tracks(&data), vec![ids.other.clone(), ids.middle.clone(), ids.zulu.clone()]);
    assert_eq!(stored_entry_ids(&data), vec![2, 4, 3], "moving a visible entry leaves the hidden one untouched");

    let (status, _) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "position_version": 0, "ops": [{ "op": "clear" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert!(data.play_queue.entries.is_empty(), "clear drops hidden entries too");

    seed_queue(&env, seed()).await;
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "position_version": 0, "ops": [{ "op": "play", "track_ids": [ids.alpha], "start_index": 0 }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 5, "created_entry_ids": [4], "position_version": 1 }));
    let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(stored_tracks(&data), vec![ids.alpha.clone()], "play drops hidden entries too");
    assert_eq!(data.play_queue.current_entry_id, Some(4));
}

#[tokio::test]
async fn queue_get_pages_visible_entries_and_around_current() {
    let env = setup_env().await;
    let ids = &env.ids;
    seed_queue(
        &env,
        queue_of(
            &[ids.alpha.clone(), ids.other.clone(), ids.abbey_one.clone(), ids.zulu.clone(), ids.middle.clone()],
            Some(4),
            9000,
            9,
        ),
    )
    .await;
    let page_ids = |page: &serde_json::Value| {
        page["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .map(|entry| entry["entry_id"].as_u64().expect("entry id"))
            .collect::<Vec<u64>>()
    };
    let page_tracks = |page: &serde_json::Value| {
        page["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .map(|entry| entry["track"]["id"].as_str().expect("track id").to_string())
            .collect::<Vec<String>>()
    };

    let (status, page) = get(&env.state, &env.alice, "/api/v1/me/music/queue?offset=0&limit=2").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["revision"], 9);
    assert_eq!(page["total"], 4, "the total counts visible entries only");
    assert_eq!(page["current_entry_id"], 4);
    assert_eq!(page["current_index"], 2);
    assert_eq!(page["position_ms"], 9000);
    assert_eq!(page["offset"], 0);
    assert_eq!(page["limit"], 2);
    assert_eq!(page_ids(&page), vec![1, 3]);
    assert_eq!(page_tracks(&page), vec![ids.alpha.clone(), ids.abbey_one.clone()]);

    let (status, page) = get(&env.state, &env.alice, "/api/v1/me/music/queue?offset=2&limit=2").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page_ids(&page), vec![4, 5]);
    assert_eq!(page_tracks(&page), vec![ids.zulu.clone(), ids.middle.clone()]);

    let (status, page) = get(&env.state, &env.alice, "/api/v1/me/music/queue?offset=4&limit=2").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], 4);
    assert_eq!(page_ids(&page), Vec::<u64>::new());

    let (status, page) = get(&env.state, &env.alice, "/api/v1/me/music/queue?around=current&limit=2").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["offset"], 2, "the around page holds the current entry");
    assert_eq!(page_ids(&page), vec![4, 5]);
    assert_eq!(page["current_index"], 2);

    let (status, page) = get(&env.state, &env.alice, "/api/v1/me/music/queue").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["limit"], 100, "the default queue limit is 100");
    assert_eq!(page_ids(&page), vec![1, 3, 4, 5]);

    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/queue?limit=0").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "invalid_limit" }));
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/queue?offset=x").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "invalid_offset" }));
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/queue?around=elsewhere").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "invalid_around" }));
}

#[tokio::test]
async fn queue_ops_over_the_limit_answer_400_and_store_nothing() {
    let env = setup_env().await;
    let ids = &env.ids;
    let mut queue = QueueData::default();
    for _ in 0..5000 {
        queue.push_entry(&ids.alpha);
    }
    queue.current_entry_id = Some(1);
    queue.revision = 2;
    seed_queue(&env, queue).await;

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.alpha] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "limit" }), "the limit body is exact");
    let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(data.play_queue.entries.len(), 5000, "the rejected append stored nothing");
    assert_eq!(data.play_queue.revision, 2);
    assert_eq!(data.play_queue.next_entry_id, 5001);
}

#[tokio::test]
async fn queue_get_answers_the_same_page_as_cbor_on_accept() {
    let env = setup_env().await;
    let ids = &env.ids;
    seed_queue(&env, queue_of(&[ids.alpha.clone(), ids.zulu.clone()], Some(2), 42, 5)).await;

    let (status, json_page) = get(&env.state, &env.alice, "/api/v1/me/music/queue").await;
    assert_eq!(status, StatusCode::OK, "{json_page}");
    let expected: MusicQueuePageDto = serde_json::from_value(json_page.clone()).expect("json page parses");
    assert_eq!(expected.revision, 5);
    assert_eq!(expected.total, 2);
    assert_eq!(expected.current_entry_id, Some(2));
    assert_eq!(expected.current_index, Some(1));
    assert_eq!(expected.entries.len(), 2);
    assert_eq!(expected.entries[0].entry_id, 1);
    assert_eq!(expected.entries[0].track.id, ids.alpha);
    assert_eq!(expected.entries[1].entry_id, 2);
    assert_eq!(expected.entries[1].track.id, ids.zulu);

    let request = Request::builder()
        .method("GET")
        .uri("/api/v1/me/music/queue")
        .header("Authorization", format!("Bearer {}", env.alice))
        .header("Accept", "application/cbor")
        .body(Body::empty())
        .expect("request builds");
    let response = router(&env.state).oneshot(request).await.expect("router answers");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header_text(response.headers(), "content-type").as_deref(),
        Some("application/cbor"),
        "the CBOR accept negotiates a CBOR answer"
    );
    let bytes = to_bytes(response.into_body(), 10_000_000).await.expect("body reads");
    let page: MusicQueuePageDto = shared::utils::bin_deserialize(&bytes).expect("cbor page parses");
    assert_eq!(page, expected, "CBOR and JSON carry the same page");
}

#[tokio::test]
async fn queue_remove_after_and_shuffle_after_reach_entries_outside_one_window() {
    let env = setup_env().await;
    let ids = &env.ids;
    let big_queue = || {
        let mut queue = QueueData::default();
        for _ in 0..5_000 {
            queue.push_entry(&ids.alpha);
        }
        queue.current_entry_id = Some(1);
        queue.revision = 2;
        queue
    };
    let snapshot = |env: &Env| {
        let state = env.state.clone();
        async move { state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot") }
    };

    seed_queue(&env, big_queue()).await;
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [{ "op": "remove_after", "entry_id": 2500 }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 3, "created_entry_ids": [], "position_version": 0 }));
    let data = snapshot(&env).await;
    assert_eq!(data.play_queue.entries.len(), 2500, "entries past one window page are gone too");
    assert_eq!(data.play_queue.entries.last().expect("last entry").entry_id, 2500);
    assert_eq!(data.play_queue.revision, 3);

    seed_queue(&env, big_queue()).await;
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [{ "op": "shuffle_after", "entry_id": 4990, "seed": 7 }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = snapshot(&env).await;
    assert_eq!(data.play_queue.entries.len(), 5000);
    assert_eq!(data.play_queue.entries[4989].entry_id, 4990, "the prefix before the anchor keeps its order");
    assert_eq!(
        data.play_queue.entries[4990..].iter().map(|entry| entry.entry_id).collect::<Vec<_>>(),
        vec![4993, 4996, 4994, 4991, 4995, 4997, 4998, 4992, 5000, 4999],
        "seed 7 shuffles the last ten entries into this exact order"
    );
    assert!(
        data.play_queue.entries.windows(2).all(|pair| pair[0].order < pair[1].order),
        "order keys stay ascending after the batch rewrite"
    );

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [{ "op": "remove_after", "entry_id": 9999 }] })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body, serde_json::json!({ "error": "queue_superseded", "position_version": 0 }));
    assert_eq!(snapshot(&env).await.play_queue.entries.len(), 5000, "the rejected edit stored nothing");
}

#[tokio::test]
async fn queue_artist_source_appends_unplayed_album_tracks_after_top_tracks() {
    let env = setup_env().await;
    let ids = &env.ids;
    // Alice played abbey_one (count 5) but never abbey_two, so the
    // artist source keeps the top track first and appends the rest
    // of the Abbey album in album order.
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({
            "position_version": 0,
            "ops": [{ "op": "play_source", "source": { "source": "artist", "id": ids.alpha_artist } }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 1, "created_entry_ids": [1, 2], "position_version": 1 }));
    let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    let queued: Vec<String> = snapshot.play_queue.entries.iter().map(|entry| entry.track_id.clone()).collect();
    assert_eq!(queued, vec![ids.abbey_one.clone(), ids.abbey_two.clone()]);

    // Mallory never played the only track of the other artist, so
    // the source still expands instead of answering 404.
    let (status, body) = call_jwt(
        &env.state,
        &env.mallory,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({
            "position_version": 0,
            "ops": [{ "op": "play_source", "source": { "source": "artist", "id": ids.other_artist } }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 1, "created_entry_ids": [1], "position_version": 1 }));
    let snapshot = env.state.subsonic_users.snapshot("music:mallory-id").await.expect("snapshot");
    let queued: Vec<String> = snapshot.play_queue.entries.iter().map(|entry| entry.track_id.clone()).collect();
    assert_eq!(queued, vec![ids.other.clone()]);
}

#[tokio::test]
async fn queue_play_source_expands_visible_tracks_without_the_browser() {
    let env = setup_env().await;
    let ids = &env.ids;
    let queue_tracks = |env: &Env| {
        let state = env.state.clone();
        async move {
            let snapshot = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
            (
                snapshot.play_queue.entries.iter().map(|entry| entry.track_id.clone()).collect::<Vec<String>>(),
                snapshot.play_queue.current_entry_id,
                snapshot.play_queue.revision,
            )
        }
    };
    let play_source = |env: &Env, position_version: u64, source: serde_json::Value| {
        let state = env.state.clone();
        let token = env.alice.clone();
        async move {
            call_jwt(
                &state,
                &token,
                "POST",
                "/api/v1/me/music/queue/ops",
                Some(serde_json::json!({ "position_version": position_version, "ops": [{ "op": "play_source", "source": source }] })),
            )
            .await
        }
    };

    // pl-mine holds [abbey_one, other (hidden for alice), zulu].
    let (status, body) = play_source(&env, 0, serde_json::json!({ "source": "playlist", "id": "pl-mine" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 1, "created_entry_ids": [1, 2], "position_version": 1 }));
    assert_eq!(
        queue_tracks(&env).await,
        (vec![ids.abbey_one.clone(), ids.zulu.clone()], Some(1), 1),
        "hidden tracks never enter the played queue"
    );

    let (status, body) =
        play_source(&env, 1, serde_json::json!({ "source": "album", "id": ids.abbey_album, "start_index": 1 })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 2, "created_entry_ids": [3, 4], "position_version": 2 }));
    assert_eq!(
        queue_tracks(&env).await,
        (vec![ids.abbey_one.clone(), ids.abbey_two.clone()], Some(4), 2),
        "the start track becomes current"
    );

    // Seed 42 shuffles [abbey_one, zulu] to [zulu, abbey_one].
    let (status, body) =
        play_source(&env, 2, serde_json::json!({ "source": "playlist", "id": "pl-mine", "shuffle_seed": 42 })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 3, "created_entry_ids": [5, 6], "position_version": 3 }));
    assert_eq!(
        queue_tracks(&env).await,
        (vec![ids.zulu.clone(), ids.abbey_one.clone()], Some(5), 3),
        "the seed fixes the shuffled order"
    );

    // Beta Band top tracks by play count: alpha (4) before zulu (2).
    let (status, body) = play_source(&env, 3, serde_json::json!({ "source": "artist", "id": ids.beta_artist })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        queue_tracks(&env).await,
        (vec![ids.alpha.clone(), ids.zulu.clone()], Some(7), 4),
        "an artist source plays its top tracks"
    );

    let (status, body) = play_source(&env, 4, serde_json::json!({ "source": "genre", "id": "Rock" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        queue_tracks(&env).await,
        (vec![ids.alpha.clone(), ids.zulu.clone()], Some(9), 5),
        "a genre source plays its songs by title"
    );

    // Mallory public playlist holds [other (hidden), abbey_one].
    let (status, body) = play_source(&env, 5, serde_json::json!({ "source": "playlist", "id": "pl-public" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 6, "created_entry_ids": [11], "position_version": 6 }));
    assert_eq!(
        queue_tracks(&env).await,
        (vec![ids.abbey_one.clone()], Some(11), 6),
        "a public playlist plays its visible tracks only"
    );
}

#[tokio::test]
async fn queue_sources_reject_unknown_empty_and_out_of_range_sources() {
    let env = setup_env().await;
    let ids = &env.ids;
    let hidden = ids.other.clone();
    env.state
        .subsonic_users
        .update("music:alice-id", move |data| {
            data.upsert_playlist(PlaylistData {
                id: "pl-empty".to_string(),
                name: "Empty Visible".to_string(),
                comment: None,
                public: false,
                created_ms: 1_000,
                changed_ms: 2_000,
                entries: vec![hidden.clone(), hidden],
                source_url: None,
                order: 93,
                revision: 0,
            });
            Ok(())
        })
        .await
        .expect("seed empty playlist");
    let cases: Vec<(serde_json::Value, StatusCode, Option<&str>)> = vec![
        (serde_json::json!({ "source": "playlist", "id": "pl-nope" }), StatusCode::NOT_FOUND, None),
        (serde_json::json!({ "source": "playlist", "id": "pl-empty" }), StatusCode::NOT_FOUND, None),
        (serde_json::json!({ "source": "album", "id": "al-nope" }), StatusCode::NOT_FOUND, None),
        (serde_json::json!({ "source": "genre", "id": "Nope" }), StatusCode::NOT_FOUND, None),
        (
            serde_json::json!({ "source": "album", "id": ids.abbey_album, "start_index": 2 }),
            StatusCode::BAD_REQUEST,
            Some("invalid_start_index"),
        ),
        (serde_json::json!({ "source": "bogus", "id": "x" }), StatusCode::BAD_REQUEST, Some("invalid_source")),
    ];
    for (source, expected_status, expected_error) in cases {
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [{ "op": "play_source", "source": source }] })),
        )
        .await;
        assert_eq!(status, expected_status, "{body}");
        if let Some(error) = expected_error {
            assert_eq!(body, serde_json::json!({ "error": error }));
        }
        let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(snapshot.play_queue.entries.len(), 0, "a rejected source stores nothing");
        assert_eq!(snapshot.play_queue.revision, 0, "a rejected source keeps the revision");
    }
}

#[tokio::test]
async fn queue_append_source_appends_shuffled_and_stops_at_the_limit() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(
            serde_json::json!({ "ops": [{ "op": "append_source", "source": { "source": "album", "id": ids.zoo_album } }] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 1, "created_entry_ids": [1, 2], "position_version": 0 }));
    // Seed 42 shuffles [alpha, zulu] to [zulu, alpha].
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({
            "ops": [{
                "op": "append_source",
                "source": { "source": "album", "id": ids.zoo_album, "shuffle_seed": 42 },
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 2, "created_entry_ids": [3, 4], "position_version": 0 }));
    let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    let queued: Vec<String> = snapshot.play_queue.entries.iter().map(|entry| entry.track_id.clone()).collect();
    assert_eq!(
        queued,
        vec![ids.alpha.clone(), ids.zulu.clone(), ids.zulu.clone(), ids.alpha.clone()],
        "the appended source lands shuffled"
    );

    // A queue one below the cap takes only the first source track.
    let env = setup_env().await;
    let ids = &env.ids;
    let filler = vec![ids.abbey_one.clone(); 4_999];
    env.state
        .subsonic_users
        .update("music:alice-id", move |data| {
            let mut queue = data.play_queue.clone();
            queue.insert_at(0, &filler);
            data.replace_queue(queue);
            Ok(())
        })
        .await
        .expect("seed queue");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(
            serde_json::json!({ "ops": [{ "op": "append_source", "source": { "source": "album", "id": ids.zoo_album } }] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created_entry_ids"].as_array().expect("created").len(), 1, "only the room left appends");
    let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(snapshot.play_queue.entries.len(), 5_000);
    assert_eq!(
        snapshot.play_queue.entries.last().expect("last entry").track_id,
        ids.alpha,
        "the expansion stops at the limit in source order"
    );
}

#[tokio::test]
async fn queue_play_source_caps_at_the_queue_limit() {
    let env = setup_env().await;
    let ids = &env.ids;
    let big = ids.abbey_one.clone();
    env.state
        .subsonic_users
        .update("music:alice-id", move |data| {
            data.upsert_playlist(PlaylistData {
                id: "pl-big".to_string(),
                name: "Big".to_string(),
                comment: None,
                public: false,
                created_ms: 1_000,
                changed_ms: 2_000,
                entries: vec![big; 6_000],
                source_url: None,
                order: 94,
                revision: 0,
            });
            Ok(())
        })
        .await
        .expect("seed big playlist");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(
            serde_json::json!({ "position_version": 0, "ops": [{ "op": "play_source", "source": { "source": "playlist", "id": "pl-big" } }] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revision"], 1);
    assert_eq!(body["created_entry_ids"].as_array().expect("created").len(), 5_000);
    let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(snapshot.play_queue.entries.len(), 5_000, "the played queue caps at the limit");
    assert_eq!(snapshot.play_queue.current_entry_id, Some(1));
    assert!(
        snapshot.play_queue.entries.iter().all(|entry| entry.track_id == ids.abbey_one),
        "every capped entry is the seeded track"
    );
}

#[tokio::test]
async fn queue_play_source_validates_start_index_against_the_capped_list() {
    let env = setup_env().await;
    let ids = &env.ids;
    env.state
        .subsonic_users
        .update("music:alice-id", |data| {
            let order = data.next_playlist_order;
            data.next_playlist_order = data.next_playlist_order.saturating_add(1);
            data.upsert_playlist(PlaylistData {
                id: "pl-huge".to_string(),
                name: "Huge".to_string(),
                comment: None,
                public: false,
                created_ms: 1,
                changed_ms: 1,
                entries: vec![ids.abbey_one.clone(); MAX_PLAY_QUEUE_ENTRIES + 1],
                source_url: None,
                order,
                revision: 0,
            });
            Ok(())
        })
        .await
        .expect("seed huge playlist");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({
            "ops": [{ "op": "play_source", "source": { "source": "playlist", "id": "pl-huge", "start_index": MAX_PLAY_QUEUE_ENTRIES } }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "invalid_start_index" }));
    let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert!(snapshot.play_queue.entries.is_empty(), "the rejected play stored nothing");

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({
            "position_version": 0, "ops": [{ "op": "play_source", "source": { "source": "playlist", "id": "pl-huge", "start_index": MAX_PLAY_QUEUE_ENTRIES - 1 } }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(snapshot.play_queue.entries.len(), MAX_PLAY_QUEUE_ENTRIES);
    assert_eq!(snapshot.play_queue.current_entry_id, Some(MAX_PLAY_QUEUE_ENTRIES as u64));
}

#[tokio::test]
async fn queue_source_append_truncates_against_the_working_queue() {
    let env = setup_env().await;
    let ids = &env.ids;
    seed_queue(&env, queue_of(&vec![ids.alpha.clone(); MAX_PLAY_QUEUE_ENTRIES], Some(1), 0, 7)).await;
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "position_version": 0, "ops": [
            { "op": "remove", "entry_ids": [1] },
            { "op": "append_source", "source": { "source": "album", "id": ids.abbey_album } }
        ] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["created_entry_ids"].as_array().expect("created ids").len(),
        1,
        "one source track fits the freed slot: {body}"
    );
    let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(data.play_queue.entries.len(), MAX_PLAY_QUEUE_ENTRIES);
    assert_eq!(
        data.play_queue.entries.last().expect("last entry").track_id,
        ids.abbey_one,
        "the first album track took the freed slot"
    );

    seed_queue(&env, queue_of(&vec![ids.alpha.clone(); MAX_PLAY_QUEUE_ENTRIES - 1], None, 0, 3)).await;
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [
            { "op": "append_source", "source": { "source": "album", "id": ids.abbey_album } },
            { "op": "append_source", "source": { "source": "album", "id": ids.abbey_album } }
        ] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created_entry_ids"].as_array().expect("created ids").len(), 1, "{body}");
    let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(data.play_queue.entries.len(), MAX_PLAY_QUEUE_ENTRIES);
}

#[tokio::test]
async fn queue_position_version_guards_position_writes() {
    let env = setup_env().await;
    let ids = &env.ids;
    seed_queue(&env, queue_of(&[ids.alpha.clone(), ids.zulu.clone()], Some(1), 100, 3)).await;

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "PUT",
        "/api/v1/me/music/queue/position",
        Some(serde_json::json!({ "revision": 3, "entry_id": 2, "position_ms": 5000, "position_version": 7 })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body,
        serde_json::json!({ "error": "position_superseded", "position_version": 0 }),
        "the conflict carries the stored position version"
    );

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "PUT",
        "/api/v1/me/music/queue/position",
        Some(serde_json::json!({ "revision": 3, "entry_id": 2, "position_ms": 5000, "position_version": 0 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 3, "entry_id": 2, "position_ms": 5000, "position_version": 1 }));

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "PUT",
        "/api/v1/me/music/queue/position",
        Some(serde_json::json!({ "revision": 3, "entry_id": 2, "position_ms": 9000, "position_version": 0 })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body,
        serde_json::json!({ "error": "position_superseded", "position_version": 1 }),
        "the conflict carries the version the earlier write bumped to"
    );
    let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(data.play_queue.position_ms, 5000, "the delayed older save stored nothing");

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "PUT",
        "/api/v1/me/music/queue/position",
        Some(serde_json::json!({ "revision": 3, "entry_id": 2, "position_ms": 9000, "position_version": 1 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["position_version"], 2);

    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/queue?offset=0&limit=10").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["position_version"], 2, "the queue page carries the current position version: {body}");

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.middle] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["position_version"], 2, "content ops return the current position version: {body}");
}

#[tokio::test]
async fn queue_ops_current_writers_require_the_position_version() {
    let env = setup_env().await;
    let ids = &env.ids;
    seed_queue(&env, queue_of(&[ids.alpha.clone(), ids.zulu.clone()], Some(1), 100, 3)).await;

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(
            serde_json::json!({ "revision": 3, "ops": [{ "op": "set_current", "entry_id": 2, "position_ms": 7000 }] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "a set_current without the position version is rejected: {body}");
    assert_eq!(body, serde_json::json!({ "error": "position_superseded", "position_version": 0 }));
    let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(data.play_queue.current_entry_id, Some(1), "the rejected set_current stored nothing");
    assert_eq!(data.play_queue.position_ms, 100);
    assert_eq!(data.play_queue.revision, 3);

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({
            "revision": 3, "position_version": 7,
            "ops": [{ "op": "set_current", "entry_id": 2, "position_ms": 7000 }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "a stale position version is rejected: {body}");
    assert_eq!(body, serde_json::json!({ "error": "position_superseded", "position_version": 0 }));

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({
            "revision": 3, "position_version": 0,
            "ops": [{ "op": "set_current", "entry_id": 2, "position_ms": 7000 }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 4, "created_entry_ids": [], "position_version": 1 }));

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [{ "op": "play", "track_ids": [ids.alpha], "start_index": 0 }] })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "a delayed play without the current version is rejected: {body}");
    assert_eq!(body, serde_json::json!({ "error": "position_superseded", "position_version": 1 }));
    let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(data.play_queue.entries.len(), 2, "the rejected play stored nothing");
    assert_eq!(data.play_queue.current_entry_id, Some(2));

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(
            serde_json::json!({ "position_version": 1, "ops": [{ "op": "play", "track_ids": [ids.alpha], "start_index": 0 }] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, serde_json::json!({ "revision": 5, "created_entry_ids": [3], "position_version": 2 }));

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.middle] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "a content-only batch needs no position version: {body}");
    assert_eq!(body["position_version"], 2, "content ops do not bump the position version: {body}");

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [{ "op": "remove", "entry_ids": [3] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "removing the current entry without the version is rejected: {body}");
    assert_eq!(body, serde_json::json!({ "error": "position_superseded", "position_version": 2 }));

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "position_version": 2, "ops": [{ "op": "remove", "entry_ids": [3] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["position_version"], 3, "removing the current entry bumps the position version: {body}");
    let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(data.play_queue.current_entry_id, Some(4), "the fallback entry becomes current");
}

#[tokio::test]
async fn queue_ops_batch_over_the_op_limit_answers_limit_and_stores_nothing() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (_, before) = get(&env.state, &env.alice, "/api/v1/me/music/queue").await;
    let ops: Vec<serde_json::Value> =
        (0..65).map(|_| serde_json::json!({ "op": "append", "track_ids": [ids.alpha] })).collect();
    let (status, body) =
        call_jwt(&env.state, &env.alice, "POST", "/api/v1/me/music/queue/ops", Some(serde_json::json!({ "ops": ops })))
            .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "limit" }));
    let (_, after) = get(&env.state, &env.alice, "/api/v1/me/music/queue").await;
    assert_eq!(after["total"], before["total"], "the rejected batch stored nothing");
}

#[tokio::test]
async fn queue_ops_retained_expansions_are_bounded_and_a_remove_frees_room() {
    let env = setup_env().await;
    let ids = &env.ids;
    let big = ids.alpha.clone();
    env.state
        .subsonic_users
        .update("music:alice-id", move |data| {
            for (index, id) in ["pl-big-1", "pl-big-2", "pl-big-3"].iter().enumerate() {
                data.upsert_playlist(PlaylistData {
                    id: id.to_string(),
                    name: "Big".to_string(),
                    comment: None,
                    public: false,
                    created_ms: 1_000,
                    changed_ms: 2_000,
                    entries: vec![big.clone(); MAX_PLAY_QUEUE_ENTRIES],
                    source_url: None,
                    order: 90 + index as u64,
                    revision: 0,
                });
            }
            Ok(())
        })
        .await
        .expect("seed big playlists");
    let source_op =
        |id: &str| serde_json::json!({ "op": "append_source", "source": { "source": "playlist", "id": id } });

    // The same source twice shares one expansion: 5000 retained
    // ids fit the bound and the second append finds no room.
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [source_op("pl-big-1"), source_op("pl-big-1")] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created_entry_ids"].as_array().expect("created").len(), MAX_PLAY_QUEUE_ENTRIES);

    // Three distinct 5000-id expansions retain 15000 ids and
    // answer limit before anything applies.
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "ops": [source_op("pl-big-1"), source_op("pl-big-2"), source_op("pl-big-3")] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "limit" }));
    let (_, queue) = get(&env.state, &env.alice, "/api/v1/me/music/queue").await;
    assert_eq!(queue["total"], MAX_PLAY_QUEUE_ENTRIES, "the rejected batch stored nothing");

    // A clear earlier in the batch frees the room a later
    // append source then fills.
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/queue/ops",
        Some(serde_json::json!({ "position_version": 0, "ops": [{ "op": "clear" }, source_op("pl-big-2")] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created_entry_ids"].as_array().expect("created").len(), MAX_PLAY_QUEUE_ENTRIES);
}
