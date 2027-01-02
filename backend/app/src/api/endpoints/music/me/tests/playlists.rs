use super::*;

#[tokio::test]
async fn playlists_list_own_and_public_with_visible_counts() {
    let env = setup_env().await;
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 3);
    assert_eq!(item_ids(&body), vec!["pl-mine", "pl-alice-public", "pl-public"]);
    assert_eq!(body["items"][0]["owner"], "alice");
    assert_eq!(body["items"][0]["public"], false);
    assert_eq!(body["items"][0]["song_count"], 2, "invisible entry stays hidden");
    assert_eq!(body["items"][0]["duration_secs"], 100 + 130);
    assert_eq!(body["items"][2]["owner"], "mallory");
    assert_eq!(body["items"][2]["song_count"], 1, "only the visible entry counts");

    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists/pl-mine").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "Mine");
    assert_eq!(titles(body["items"].as_array().expect("tracks")), vec!["Abbey One", "Zulu Song"]);

    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists/pl-public").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["owner"], "mallory");
    assert_eq!(titles(body["items"].as_array().expect("tracks")), vec!["Abbey One"]);

    for uri in ["/api/v1/me/music/playlists/pl-private", "/api/v1/me/music/playlists/pl-nope"] {
        let (status, body) = get(&env.state, &env.alice, uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        assert_eq!(body, serde_json::json!({ "error": "not_found" }));
    }
    let (status, _) = get(&env.state, &env.mallory, "/api/v1/me/music/playlists/pl-mine").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "private playlist of alice");
}

#[tokio::test]
async fn playlists_page_items_carry_their_own_summaries_and_the_total() {
    let env = setup_env().await;
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists?limit=1&offset=0").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 3);
    assert_eq!(item_ids(&body), vec!["pl-mine"]);
    assert_eq!(body["items"][0]["owner"], "alice");
    assert_eq!(body["items"][0]["song_count"], 2);
    assert_eq!(body["items"][0]["duration_secs"], 100 + 130);

    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists?limit=1&offset=1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 3);
    assert_eq!(item_ids(&body), vec!["pl-alice-public"]);
    assert_eq!(body["items"][0]["song_count"], 1);
    assert_eq!(body["items"][0]["duration_secs"], 120);

    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists?limit=1&offset=2").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 3);
    assert_eq!(item_ids(&body), vec!["pl-public"]);
    assert_eq!(body["items"][0]["owner"], "mallory");
    assert_eq!(body["items"][0]["song_count"], 1);
    assert_eq!(body["items"][0]["duration_secs"], 100);

    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists?own=true&limit=1&offset=1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 2);
    assert_eq!(item_ids(&body), vec!["pl-alice-public"]);
    assert_eq!(body["items"][0]["song_count"], 1);
    assert_eq!(body["items"][0]["duration_secs"], 120);
}

#[test]
fn playlist_page_entry_drops_private_and_deleted_and_answers_the_current_record() {
    let mut song = test_track("Song", "Artist", "Album");
    song.duration_secs = Some(42);
    let index = Arc::new(MusicIndex::build(
        &[entry("/lib/Artist/Album/01 - Song.mp3", song)],
        &[MusicScanDir {
            path: "/lib".to_string(),
            name: String::new(),
            content_type: LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        }],
        "The",
    ));
    // The build generates the track id from the path, so read
    // it from the index: the summary below must walk the one
    // visible entry instead of answering zero for a wrong id.
    let track_id = index.tracks()[0].id.to_string();
    assert!(track_id.starts_with("tr-") && track_id.len() > 3, "generated track id: {track_id}");
    let view = MusicView::build(Arc::clone(&index), Arc::new(TargetMusicSet::new([track_id.clone()])));
    let hidden_view = MusicView::build(Arc::clone(&index), Arc::new(TargetMusicSet::new(Vec::<String>::new())));
    let header = crate::api::model::PlaylistHeaderInfo {
        id: "pl-1".to_string(),
        name: "One".to_string(),
        comment: None,
        public: true,
        created_ms: 1,
        changed_ms: 2,
        source_url: None,
        revision: 3,
        entry_count: 1,
    };
    let data_with = |playlist: PlaylistData| UserStateData { playlists: vec![playlist], ..UserStateData::default() };
    let playlist = |public: bool, revision: u64| PlaylistData {
        id: "pl-1".to_string(),
        name: "One".to_string(),
        comment: None,
        public,
        created_ms: 1,
        changed_ms: 2,
        entries: vec![track_id.clone()],
        source_url: None,
        order: 0,
        revision,
    };
    let empty = |view: &MusicView, own: bool| playlist_page_entry(view, &UserStateData::default(), &header, own);
    assert_eq!(empty(&view, false), None, "a deleted playlist drops out for another owner");
    assert_eq!(empty(&view, true), None, "a deleted playlist drops out for its owner");
    let entry_of = |view: &MusicView, data: &UserStateData, own: bool| {
        playlist_page_entry(view, data, &header, own).map(|(current, summary)| (current.id, current.revision, summary))
    };
    assert_eq!(
        entry_of(&view, &data_with(playlist(false, 3)), false),
        None,
        "a private playlist drops out for another owner"
    );
    assert_eq!(
        entry_of(&view, &data_with(playlist(false, 3)), true),
        Some(("pl-1".to_string(), 3, (1, 42, None))),
        "the owner keeps its private playlist, summarizing the visible entry"
    );
    assert_eq!(
        entry_of(&hidden_view, &data_with(playlist(false, 3)), true),
        Some(("pl-1".to_string(), 3, (0, 0, None))),
        "an invisible entry contributes no count or duration"
    );
    assert_eq!(
        entry_of(&view, &data_with(playlist(true, 4)), false),
        Some(("pl-1".to_string(), 4, (1, 42, None))),
        "a moved public playlist answers its current revision"
    );
}

#[test]
fn playlist_page_derives_total_and_slice_from_eligible_headers() {
    let playlist = |id: &str, public: bool| PlaylistData {
        id: id.to_string(),
        name: id.to_string(),
        comment: None,
        public,
        created_ms: 1,
        changed_ms: 1,
        entries: Vec::new(),
        source_url: None,
        order: 0,
        revision: 1,
    };
    let data = UserStateData {
        playlists: vec![playlist("pl-1", true), playlist("pl-2", false), playlist("pl-3", true)],
        ..UserStateData::default()
    };
    let wanted: HashSet<String> =
        ["pl-1", "pl-2", "pl-3", "pl-4"].iter().map(std::string::ToString::to_string).collect();
    assert_eq!(
        eligible_playlist_ids(&data, &wanted, false),
        HashSet::from(["pl-1".to_string(), "pl-3".to_string()]),
        "another owner loses the private and the deleted playlist"
    );
    assert_eq!(
        eligible_playlist_ids(&data, &wanted, true),
        HashSet::from(["pl-1".to_string(), "pl-2".to_string(), "pl-3".to_string()]),
        "the owner keeps its private playlist"
    );
    let header = |id: &str| {
        (
            "alice".to_string(),
            crate::api::model::PlaylistHeaderInfo {
                id: id.to_string(),
                name: id.to_string(),
                comment: None,
                public: true,
                created_ms: 1,
                changed_ms: 1,
                source_url: None,
                revision: 1,
                entry_count: 0,
            },
        )
    };
    let ids_of = |page: Vec<PlaylistListingEntry>| page.into_iter().map(|(_, listed)| listed.id).collect::<Vec<_>>();
    let eligible = [true, false, true, false];
    let (total, page) = playlist_page_from_eligible(
        vec![header("pl-1"), header("pl-2"), header("pl-3"), header("pl-4")],
        &eligible,
        0,
        1,
    );
    assert_eq!(total, 2);
    assert_eq!(ids_of(page), vec!["pl-1".to_string()]);
    let (total, page) = playlist_page_from_eligible(
        vec![header("pl-1"), header("pl-2"), header("pl-3"), header("pl-4")],
        &eligible,
        1,
        1,
    );
    assert_eq!(total, 2);
    assert_eq!(ids_of(page), vec!["pl-3".to_string()], "the second page holds the next eligible playlist");
    let (total, page) = playlist_page_from_eligible(
        vec![header("pl-1"), header("pl-2"), header("pl-3"), header("pl-4")],
        &eligible,
        2,
        1,
    );
    assert_eq!((total, ids_of(page)), (2, Vec::<String>::new()));
}

#[tokio::test]
async fn playlists_own_only_listing_excludes_other_owners() {
    let env = setup_env().await;
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists?own=true").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 2);
    assert_eq!(item_ids(&body), vec!["pl-mine", "pl-alice-public"]);
    assert_eq!(body["items"][0]["song_count"], 2);
    assert_eq!(body["items"][0]["revision"], 0);
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists?own=false").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 3, "without own=true the public playlists join again");
}

#[tokio::test]
async fn playlist_ops_remove_at_preserves_hidden_entries() {
    let env = setup_env().await;
    let ids = &env.ids;
    // pl-mine holds [abbey_one, other (hidden), zulu]; visible
    // position 1 is zulu, so removing it keeps the hidden entry.
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-mine/ops",
        Some(serde_json::json!({ "ops": [{ "op": "remove_at", "positions": [1] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["song_count"], 1);
    assert!(body.get("tracks").is_none(), "the ops answer carries no track list: {body}");
    assert!(body.get("items").is_none(), "the ops answer carries no item list: {body}");
    let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    let playlist = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-mine").expect("playlist");
    assert_eq!(playlist.entries, vec![ids.abbey_one.clone(), ids.other.clone()]);
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-mine/ops",
        Some(serde_json::json!({ "ops": [{ "op": "remove_at", "positions": [0] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["song_count"], 0);
    let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    let playlist = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-mine").expect("playlist");
    assert_eq!(playlist.entries, vec![ids.other.clone()]);
}

#[tokio::test]
async fn playlist_detail_pages_its_tracks_and_answers_cbor() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (status, created) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists",
        Some(serde_json::json!({ "name": "Paged", "track_ids": [ids.alpha, ids.zulu, ids.middle] })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let playlist_id = created["id"].as_str().expect("created playlist id").to_string();
    assert!(created.get("items").is_none(), "the create answer carries no track page: {created}");
    assert_eq!(created["song_count"], 3);

    let uri = format!("/api/v1/me/music/playlists/{playlist_id}?offset=1&limit=1");
    let (status, headers, bytes) = get_raw(&env.state, &env.alice, &uri, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get("content-length").is_none(), "the playlist detail streams");
    let json_detail: shared::model::MusicPlaylistDetailDto =
        serde_json::from_slice(&bytes).expect("json detail parses");
    assert_eq!(json_detail.playlist.id, playlist_id);
    assert_eq!(json_detail.playlist.song_count, 3, "the count covers the whole playlist, not the page");
    assert_eq!(json_detail.total, 3, "the total covers the whole playlist, not the page");
    assert_eq!(
        json_detail.items.iter().map(|track| track.id.clone()).collect::<Vec<_>>(),
        vec![ids.zulu.clone()],
        "offset 1 with limit 1 holds the second visible track"
    );

    let (status, headers, bytes) = get_raw(&env.state, &env.alice, &uri, Some("application/cbor")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "content-type").as_deref(), Some("application/cbor"));
    let cbor_detail: shared::model::MusicPlaylistDetailDto =
        shared::utils::bin_deserialize(&bytes).expect("cbor detail parses");
    assert_eq!(cbor_detail, json_detail, "CBOR and JSON carry the same playlist detail");

    let (status, body) = get(&env.state, &env.alice, &format!("/api/v1/me/music/playlists/{playlist_id}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"].as_array().expect("items").len(), 3, "no paging params answer the default page");
    assert_eq!(body["total"], 3);
    let (status, body) =
        get(&env.state, &env.alice, &format!("/api/v1/me/music/playlists/{playlist_id}?limit=0")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, serde_json::json!({ "error": "invalid_limit" }));
}

#[tokio::test]
async fn rejected_playlist_update_keeps_name_and_private_flag() {
    let env = setup_env().await;
    let ids = &env.ids;
    let hidden = ids.other.clone();
    env.state
        .subsonic_users
        .update("music:alice-id", move |data| {
            data.upsert_playlist(PlaylistData {
                id: "pl-f1".to_string(),
                name: "Mine F1".to_string(),
                comment: None,
                public: false,
                created_ms: 1_000,
                changed_ms: 2_000,
                entries: vec![hidden; 4_999],
                source_url: None,
                order: 99,
                revision: 0,
            });
            Ok(())
        })
        .await
        .expect("seed playlist");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-f1/ops",
        Some(serde_json::json!({
            "ops": [
                { "op": "rename", "name": "Renamed" },
                { "op": "set_public", "public": true },
                { "op": "append", "track_ids": [ids.abbey_one, ids.zulu] },
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "playlist entry limit of 5000 exceeded" }));
    let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    let playlist = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-f1").expect("playlist");
    assert_eq!(playlist.name, "Mine F1", "a rejected update keeps the old name");
    assert!(!playlist.public, "a rejected update keeps the playlist private");
    assert_eq!(playlist.entries.len(), 4_999, "a rejected update keeps the stored entries");
}

#[tokio::test]
async fn playlist_detail_without_limit_answers_the_default_page() {
    let env = setup_env().await;
    let track = env.ids.abbey_one.clone();
    env.state
        .subsonic_users
        .update("music:alice-id", move |data| {
            data.upsert_playlist(PlaylistData {
                id: "pl-p1".to_string(),
                name: "Paged Sixty".to_string(),
                comment: None,
                public: false,
                created_ms: 1_000,
                changed_ms: 2_000,
                entries: vec![track; 60],
                source_url: None,
                order: 99,
                revision: 0,
            });
            Ok(())
        })
        .await
        .expect("seed playlist");
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists/pl-p1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["song_count"], 60);
    assert_eq!(body["total"], 60, "the envelope total covers the whole playlist");
    assert_eq!(body["items"].as_array().expect("items").len(), 50, "no limit answers the default page");
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists/pl-p1?limit=100").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 60);
    assert_eq!(body["items"].as_array().expect("items").len(), 60);
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists/pl-p1?offset=55&limit=100").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 60);
    assert_eq!(body["items"].as_array().expect("items").len(), 5);
}

#[tokio::test]
async fn playlist_ops_apply_each_edit_and_answer_the_header_only() {
    let env = setup_env().await;
    let ids = &env.ids;
    let seeded =
        vec![ids.abbey_one.clone(), ids.other.clone(), ids.zulu.clone(), ids.other.clone(), ids.middle.clone()];
    let seed_entries = seeded.clone();
    env.state
        .subsonic_users
        .update("music:alice-id", move |data| {
            data.upsert_playlist(PlaylistData {
                id: "pl-ops".to_string(),
                name: "Ops".to_string(),
                comment: None,
                public: false,
                created_ms: 1_000,
                changed_ms: 2_000,
                entries: seed_entries,
                source_url: None,
                order: 90,
                revision: 0,
            });
            Ok(())
        })
        .await
        .expect("seed playlist");
    let stored = |env: &Env| {
        let state = env.state.clone();
        async move {
            state
                .subsonic_users
                .snapshot("music:alice-id")
                .await
                .expect("snapshot")
                .playlists
                .into_iter()
                .find(|playlist| playlist.id == "pl-ops")
                .expect("playlist")
                .entries
        }
    };
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-ops/ops",
        Some(serde_json::json!({
            "ops": [
                { "op": "rename", "name": "Ops Renamed" },
                { "op": "set_public", "public": true },
                { "op": "set_comment", "comment": "hi" },
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], "pl-ops");
    assert_eq!(body["name"], "Ops Renamed");
    assert_eq!(body["public"], true);
    assert_eq!(body["comment"], "hi");
    assert_eq!(body["owner"], "alice");
    assert_eq!(body["song_count"], 3);
    assert_eq!(body["duration_secs"], 320);
    assert!(body.get("tracks").is_none(), "the ops answer carries no track list: {body}");
    assert!(body.get("items").is_none(), "the ops answer carries no item list: {body}");
    assert!(body["changed_ms"].as_i64().expect("changed") > 2_000, "a landed batch stamps the change");
    assert_eq!(stored(&env).await, seeded);

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-ops/ops",
        Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.alpha] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["song_count"], 4);
    assert_eq!(body["duration_secs"], 440);
    assert!(body.get("tracks").is_none(), "the ops answer carries no track list: {body}");
    assert!(body.get("items").is_none(), "the ops answer carries no item list: {body}");
    let mut with_alpha = seeded.clone();
    with_alpha.push(ids.alpha.clone());
    assert_eq!(stored(&env).await, with_alpha);

    // Visible position 1 is zulu; the hidden entries around it stay.
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-ops/ops",
        Some(serde_json::json!({ "ops": [{ "op": "remove_at", "positions": [1] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["song_count"], 3);
    assert_eq!(body["duration_secs"], 310);
    assert_eq!(
        stored(&env).await,
        vec![ids.abbey_one.clone(), ids.other.clone(), ids.other.clone(), ids.middle.clone(), ids.alpha.clone()]
    );

    // Visible [abbey_one, middle, alpha]; moving alpha to the front
    // lands before abbey_one while leading hidden entries stay put.
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-ops/ops",
        Some(serde_json::json!({ "ops": [{ "op": "move", "from": 2, "to": 0 }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        stored(&env).await,
        vec![ids.alpha.clone(), ids.abbey_one.clone(), ids.other.clone(), ids.other.clone(), ids.middle.clone()]
    );

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-ops/ops",
        Some(serde_json::json!({ "ops": [{ "op": "set_comment", "comment": null }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["comment"].is_null(), "a null comment clears it: {body}");
}

#[tokio::test]
async fn playlist_ops_move_to_the_last_visible_position_keeps_hidden_entries() {
    let env = setup_env().await;
    let ids = &env.ids;
    let entries =
        vec![ids.abbey_one.clone(), ids.other.clone(), ids.zulu.clone(), ids.other.clone(), ids.middle.clone()];
    env.state
        .subsonic_users
        .update("music:alice-id", move |data| {
            data.upsert_playlist(PlaylistData {
                id: "pl-move".to_string(),
                name: "Move".to_string(),
                comment: None,
                public: false,
                created_ms: 1_000,
                changed_ms: 2_000,
                entries,
                source_url: None,
                order: 91,
                revision: 0,
            });
            Ok(())
        })
        .await
        .expect("seed playlist");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-move/ops",
        Some(serde_json::json!({ "ops": [{ "op": "move", "from": 0, "to": 2 }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["song_count"], 3);
    assert_eq!(body["duration_secs"], 320);
    let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    let playlist = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-move").expect("playlist");
    assert_eq!(
        playlist.entries,
        vec![ids.other.clone(), ids.zulu.clone(), ids.other.clone(), ids.middle.clone(), ids.abbey_one.clone()]
    );
}

#[tokio::test]
async fn playlist_ops_reject_atomically_and_the_old_routes_are_gone() {
    let env = setup_env().await;
    let ids = &env.ids;
    let entries = vec![ids.abbey_one.clone(), ids.zulu.clone()];
    env.state
        .subsonic_users
        .update("music:alice-id", move |data| {
            data.upsert_playlist(PlaylistData {
                id: "pl-keep".to_string(),
                name: "Keep".to_string(),
                comment: None,
                public: false,
                created_ms: 1_000,
                changed_ms: 2_000,
                entries,
                source_url: None,
                order: 92,
                revision: 0,
            });
            Ok(())
        })
        .await
        .expect("seed playlist");
    let unchanged = |env: &Env| {
        let state = env.state.clone();
        async move {
            let snapshot = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
            let playlist = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-keep").expect("playlist");
            (playlist.name.clone(), playlist.public, playlist.entries.clone())
        }
    };
    let expect_kept = vec![ids.abbey_one.clone(), ids.zulu.clone()];
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-keep/ops",
        Some(serde_json::json!({
            "ops": [
                { "op": "rename", "name": "Changed" },
                { "op": "remove_at", "positions": [5] },
            ]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "invalid_position" }));
    assert_eq!(unchanged(&env).await, ("Keep".to_string(), false, expect_kept.clone()));

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-keep/ops",
        Some(serde_json::json!({ "ops": [{ "op": "move", "from": 0, "to": 2 }] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "invalid_position" }));
    assert_eq!(unchanged(&env).await, ("Keep".to_string(), false, expect_kept.clone()));

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-keep/ops",
        Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.other] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(unchanged(&env).await, ("Keep".to_string(), false, expect_kept.clone()));

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-keep/ops",
        Some(serde_json::json!({ "ops": [{ "op": "rename", "name": " " }] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "missing_name" }));

    let (status, _) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-nope/ops",
        Some(serde_json::json!({ "ops": [{ "op": "rename", "name": "Nope" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "an unknown playlist answers 404");

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-private/ops",
        Some(serde_json::json!({ "ops": [{ "op": "rename", "name": "Hacked" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "forbidden" }));

    let (status, _) = call_jwt(
        &env.state,
        &env.alice,
        "PUT",
        "/api/v1/me/music/playlists/pl-keep",
        Some(serde_json::json!({ "name": "Old" })),
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "the full-list PUT is gone");
    let (status, _) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-keep/tracks",
        Some(serde_json::json!({ "track_ids": [ids.alpha] })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "the tracks append route is gone");
    assert_eq!(unchanged(&env).await, ("Keep".to_string(), false, expect_kept));
}

#[tokio::test]
async fn playlist_ops_append_source_expands_visible_tracks_only() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-mine/ops",
        Some(
            serde_json::json!({ "ops": [{ "op": "append_source", "source": { "source": "album", "id": ids.zoo_album } }] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["song_count"], 4);
    assert!(body.get("tracks").is_none(), "the ops answer carries no track list: {body}");
    assert!(body.get("items").is_none(), "the ops answer carries no item list: {body}");
    let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    let playlist = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-mine").expect("playlist");
    let expected =
        vec![ids.abbey_one.clone(), ids.other.clone(), ids.zulu.clone(), ids.alpha.clone(), ids.zulu.clone()];
    assert_eq!(playlist.entries, expected);

    let (status, _) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-mine/ops",
        Some(
            serde_json::json!({ "ops": [{ "op": "append_source", "source": { "source": "album", "id": "al-nope" } }] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "an unknown source answers 404");
    let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    let playlist = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-mine").expect("playlist");
    assert_eq!(playlist.entries, expected, "a rejected source append stored nothing");
}

#[tokio::test]
async fn playlist_detail_answers_total_and_items_page() {
    let env = setup_env().await;
    // pl-mine holds [abbey_one, other (hidden), zulu]: two visible tracks.
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists/pl-mine?offset=0&limit=1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], "pl-mine");
    assert_eq!(body["total"], 2, "the detail envelope carries the visible total: {body}");
    assert_eq!(body["items"].as_array().expect("items array").len(), 1, "one page item: {body}");
    assert_eq!(body["items"][0]["id"], env.ids.abbey_one);
    assert!(body.get("tracks").is_none(), "the detail envelope has no tracks key: {body}");
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists/pl-mine?offset=1&limit=50").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 2);
    assert_eq!(body["items"][0]["id"], env.ids.zulu);
}

#[tokio::test]
async fn playlist_ops_reject_a_stale_revision_and_edit_duplicates_by_position() {
    let env = setup_env().await;
    let ids = &env.ids;
    env.state
        .subsonic_users
        .update("music:alice-id", |data| {
            let playlist = data.playlists.iter_mut().find(|playlist| playlist.id == "pl-mine").expect("pl-mine");
            playlist.entries = vec![ids.abbey_one.clone(), ids.abbey_one.clone(), ids.zulu.clone()];
            data.touch_playlist("pl-mine");
            Ok(())
        })
        .await
        .expect("seed duplicates");
    let (status, detail) = get(&env.state, &env.alice, "/api/v1/me/music/playlists/pl-mine").await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let revision = detail["revision"].as_u64().expect("detail carries the playlist revision");

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-mine/ops",
        Some(serde_json::json!({ "revision": revision + 99, "ops": [{ "op": "remove_at", "positions": [0] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
    let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    let playlist = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-mine").expect("playlist");
    assert_eq!(
        playlist.entries,
        vec![ids.abbey_one.clone(), ids.abbey_one.clone(), ids.zulu.clone()],
        "a stale revision applies nothing"
    );

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-mine/ops",
        Some(serde_json::json!({ "revision": revision, "ops": [{ "op": "remove_at", "positions": [1] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revision"], revision + 1, "the answer carries the bumped revision: {body}");
    let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    let playlist = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-mine").expect("playlist");
    assert_eq!(
        playlist.entries,
        vec![ids.abbey_one.clone(), ids.zulu.clone()],
        "only the second duplicate occurrence went"
    );

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-mine/ops",
        Some(serde_json::json!({ "revision": revision, "ops": [{ "op": "remove_at", "positions": [0] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
}

#[tokio::test]
async fn playlist_append_source_over_the_cap_is_rejected() {
    let env = setup_env().await;
    let ids = &env.ids;
    env.state
        .subsonic_users
        .update("music:alice-id", |data| {
            let order = data.next_playlist_order;
            data.next_playlist_order = data.next_playlist_order.saturating_add(2);
            data.upsert_playlist(PlaylistData {
                id: "pl-source-big".to_string(),
                name: "Source Big".to_string(),
                comment: None,
                public: false,
                created_ms: 1,
                changed_ms: 1,
                entries: vec![ids.abbey_one.clone(); MAX_PLAYLIST_ENTRIES + 1],
                source_url: None,
                order,
                revision: 0,
            });
            data.upsert_playlist(PlaylistData {
                id: "pl-target".to_string(),
                name: "Target".to_string(),
                comment: None,
                public: false,
                created_ms: 1,
                changed_ms: 1,
                entries: Vec::new(),
                source_url: None,
                order: order + 1,
                revision: 0,
            });
            Ok(())
        })
        .await
        .expect("seed playlists");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-target/ops",
        Some(serde_json::json!({
            "ops": [{ "op": "append_source", "source": { "source": "playlist", "id": "pl-source-big" } }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "limit" }), "an over-cap source answers the limit error");
    let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    let target = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-target").expect("target");
    assert!(target.entries.is_empty(), "nothing was appended: {:?}", target.entries.len());
}

#[tokio::test]
async fn playlist_create_with_source_lands_in_one_op() {
    let env = setup_env().await;
    let ids = &env.ids;
    let before = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot").playlists.len();
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists",
        Some(serde_json::json!({
            "name": "From Album",
            "source": { "source": "album", "id": ids.abbey_album }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["song_count"], 2, "the created playlist holds the album tracks: {body}");
    assert!(body.get("items").is_none(), "the create answer carries no track page: {body}");
    let created_id = body["id"].as_str().expect("created playlist id").to_string();
    let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    let created = snapshot.playlists.iter().find(|playlist| playlist.id == created_id).expect("created playlist");
    assert_eq!(created.entries, vec![ids.abbey_one.clone(), ids.abbey_two.clone()]);

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists",
        Some(serde_json::json!({
            "name": "From Nowhere",
            "source": { "source": "album", "id": "no-such-album" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot").playlists.len();
    assert_eq!(after, before + 1, "the failed create left no orphan playlist");
}

#[tokio::test]
async fn playlist_create_answers_the_header_only() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists",
        Some(serde_json::json!({ "name": "Fresh", "track_ids": [ids.alpha, ids.zulu] })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["name"], "Fresh");
    assert_eq!(body["song_count"], 2);
    assert_eq!(body["revision"], 1);
    assert!(body.get("items").is_none(), "the create answer carries no track page: {body}");
    let playlist_id = body["id"].as_str().expect("playlist id").to_string();
    let (status, page) = call_jwt(
        &env.state,
        &env.alice,
        "GET",
        &format!("/api/v1/me/music/playlists/{playlist_id}?offset=0&limit=1"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], 2);
    assert_eq!(page["items"].as_array().expect("items").len(), 1);
    assert_eq!(page["items"][0]["id"], ids.alpha);
}

#[tokio::test]
async fn playlist_create_rejects_an_invisible_track_and_a_long_name() {
    let env = setup_env().await;
    let ids = &env.ids;
    let before = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot").playlists.len();
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists",
        Some(serde_json::json!({ "name": "Nope", "track_ids": [ids.other] })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists",
        Some(serde_json::json!({ "name": "x".repeat(257), "track_ids": [ids.alpha] })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "name exceeds 256 characters" }));
    let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot").playlists.len();
    assert_eq!(after, before, "the rejected creates stored nothing");
}

#[tokio::test]
async fn playlist_positional_ops_reject_a_stale_view_revision() {
    let env = setup_env().await;
    let ids = &env.ids;
    let seed_entries = vec![ids.alpha.clone(), ids.zulu.clone()];
    env.state
        .subsonic_users
        .update("music:alice-id", move |data| {
            data.upsert_playlist(PlaylistData {
                id: "pl-view".to_string(),
                name: "View Bound".to_string(),
                comment: None,
                public: false,
                created_ms: 1_000,
                changed_ms: 2_000,
                entries: seed_entries,
                source_url: None,
                order: 91,
                revision: 3,
            });
            Ok(())
        })
        .await
        .expect("seed playlist");
    let (status, page) =
        call_jwt(&env.state, &env.alice, "GET", "/api/v1/me/music/playlists/pl-view?offset=0&limit=50", None).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let view_revision = page["view_revision"].as_i64().expect("view revision in the page answer");
    assert_ne!(view_revision, 0, "the page answer exposes the catalog view revision");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-view/ops",
        Some(serde_json::json!({
            "revision": 3,
            "view_revision": view_revision + 1,
            "ops": [{ "op": "remove_at", "positions": [0] }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "playlist_superseded");
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists/pl-view/ops",
        Some(serde_json::json!({
            "revision": 3,
            "view_revision": view_revision,
            "ops": [{ "op": "remove_at", "positions": [0] }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["song_count"], 1);
    assert_eq!(body["view_revision"].as_i64(), Some(view_revision));
}
