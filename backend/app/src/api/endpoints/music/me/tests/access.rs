use super::*;

#[tokio::test]
async fn capabilities_music_flag_follows_feature_id_and_catalog() {
    let env = setup_env().await;
    let flag = |value: &serde_json::Value| value["music"].as_bool().expect("music flag");
    let (status, alice) = get(&env.state, &env.alice, "/api/v1/me/capabilities").await;
    assert_eq!(status, StatusCode::OK);
    assert!(flag(&alice));
    let dto: PlayerCapabilitiesDto = serde_json::from_value(alice).expect("capabilities dto");
    assert!(dto.music);
    let (_, mallory) = get(&env.state, &env.mallory, "/api/v1/me/capabilities").await;
    assert!(flag(&mallory), "other target has its own catalog: {mallory}");
    let (_, carol) = get(&env.state, &env.carol, "/api/v1/me/capabilities").await;
    assert!(!flag(&carol), "music feature off: {carol}");
    let (_, eve) = get(&env.state, &env.eve, "/api/v1/me/capabilities").await;
    assert!(!flag(&eve), "no music id: {eve}");
    let (_, nora) = get(&env.state, &env.nora, "/api/v1/me/capabilities").await;
    assert!(!flag(&nora), "empty target catalog: {nora}");
    for (token, label) in [(&env.carol, "carol"), (&env.eve, "eve"), (&env.nora, "nora")] {
        let (status, body) = get(&env.state, token, "/api/v1/me/music/albums").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{label}: {body}");
        assert_eq!(body, serde_json::json!({ "error": "music_not_available" }), "{label}");
    }
}

#[tokio::test]
async fn music_and_radio_hide_without_the_subsonic_output() {
    let env = setup_env().await;
    persist_radio_station(&env.state, "main", "Jazz").await;
    let jazz_id = shared::model::radio_station_id("test-radio", "Jazz");
    let flag = |value: &serde_json::Value| value["music"].as_bool().expect("music flag");

    let (status, caps) = get(&env.state, &env.alice, "/api/v1/me/capabilities").await;
    assert_eq!(status, StatusCode::OK);
    assert!(flag(&caps), "{caps}");
    let (status, albums) = get(&env.state, &env.alice, "/api/v1/me/music/albums").await;
    assert_eq!(status, StatusCode::OK, "{albums}");
    assert_eq!(
        item_ids(&albums),
        vec![env.ids.abbey_album.clone(), env.ids.middle_album.clone(), env.ids.zoo_album.clone()]
    );
    let (status, radio) = get(&env.state, &env.alice, "/api/v1/me/music/radio").await;
    assert_eq!(status, StatusCode::OK, "{radio}");
    let stations = radio.as_array().expect("station array");
    assert_eq!(stations.len(), 1, "{radio}");
    assert_eq!(stations[0]["id"], jazz_id);
    assert_eq!(stations[0]["name"], "Jazz");

    remove_subsonic_outputs(&env.state);

    let (_, caps) = get(&env.state, &env.alice, "/api/v1/me/capabilities").await;
    assert!(!flag(&caps), "no subsonic output, no music capability: {caps}");
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/albums").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "music_not_available" }));
    let (status, radio) = get(&env.state, &env.alice, "/api/v1/me/music/radio").await;
    assert_eq!(status, StatusCode::OK, "{radio}");
    assert_eq!(radio, serde_json::json!([]), "the radio list follows the same gate");
}

#[tokio::test]
async fn paging_boundaries_and_bad_params_are_exact() {
    let env = setup_env().await;
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?sort=title&offset=0&limit=2").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 5);
    assert_eq!(item_ids(&body), vec![env.ids.abbey_one.clone(), env.ids.abbey_two.clone()]);
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?sort=title&offset=5&limit=2").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 5);
    assert_eq!(body["items"], serde_json::json!([]), "offset == total is an empty page");
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?limit=0").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, serde_json::json!({ "error": "invalid_limit" }));
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?limit=9999").await;
    assert_eq!(status, StatusCode::OK, "limit above the cap clamps: {body}");
    assert_eq!(body["total"], 5);
    assert_eq!(body["items"].as_array().expect("items").len(), 5);
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?offset=-1").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, serde_json::json!({ "error": "invalid_offset" }));
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?limit=abc").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, serde_json::json!({ "error": "invalid_limit" }));
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/albums?sort=bogus").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, serde_json::json!({ "error": "invalid_sort" }));
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/search").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, serde_json::json!({ "error": "missing_query" }));
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/search?q=").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, serde_json::json!({ "error": "missing_query" }));
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/search?q=%20").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, serde_json::json!({ "error": "missing_query" }));
}

#[test]
fn cover_urls_mint_once_per_cover_per_request() {
    let ctx = CoverCtx {
        secret: [7; 32],
        subject: "music:alice-id".to_string(),
        subject_handle: "0".repeat(32),
        issuer_param: None,
        cover_scope: scope::MUSIC_COVER,
        media_base: "/api/v1/music".to_string(),
        minted: std::sync::Mutex::new(HashMap::new()),
    };
    let first = ctx.cover_url("cover-a");
    assert_eq!(ctx.cover_url("cover-a"), first);
    assert_eq!(ctx.minted.lock().expect("minted lock").len(), 1);
    let other = ctx.cover_url("cover-b");
    assert_ne!(other, first);
    assert_eq!(ctx.minted.lock().expect("minted lock").len(), 2);
    assert_eq!(ctx.url_for(Some("cover-a")), Some(first));
    assert_eq!(ctx.url_for(None), None);
}

#[test]
fn media_base_keeps_the_configured_prefix() {
    assert_eq!(media_base_from_path("/api/v1/me/music/albums"), "/api/v1/music");
    assert_eq!(media_base_from_path("/api/v1/me/music/tracks/t1/stream-url"), "/api/v1/music");
    assert_eq!(media_base_from_path("/me/musicbox/api/v1/me/music/albums"), "/me/musicbox/api/v1/music");
    assert_eq!(media_base_from_path("/me/musicbox/api/v1/me/music/tracks/t1/stream-url"), "/me/musicbox/api/v1/music");
    assert_eq!(media_base_from_path("/me/music/api/v1/me/music/albums"), "/me/music/api/v1/music");
    assert_eq!(media_base_from_path("/other"), "/api/v1/music");
    assert_eq!(media_base_from_path("/api/v1/admin/music/musiconly/albums"), "/api/v1/admin-music");
    assert_eq!(
        media_base_from_path("/me/musicbox/api/v1/admin/music/musiconly/albums"),
        "/me/musicbox/api/v1/admin-music"
    );
    assert_eq!(
        media_base_from_path("/me/music/api/v1/admin/music/musiconly/tracks/t1/stream-url"),
        "/me/music/api/v1/admin-music"
    );
    assert_eq!(
        media_base_from_path("/api/v1/admin/music/prefix/api/v1/me/music/albums"),
        "/api/v1/admin/music/prefix/api/v1/music"
    );
    assert_eq!(
        media_base_from_path("/api/v1/me/music/prefix/api/v1/admin/music/musiconly/albums"),
        "/api/v1/me/music/prefix/api/v1/admin-music"
    );
}

#[tokio::test]
async fn music_json_responses_carry_private_no_store() {
    let env = setup_env().await;
    let (status, headers, _) = get_raw(&env.state, &env.alice, "/api/v1/me/music/radio", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "cache-control").as_deref(), Some("private, no-store"));

    let (status, headers, _) = get_raw(&env.state, &env.alice, "/api/v1/me/music/songs", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "cache-control").as_deref(), Some("private, no-store"));

    let reader = admin_token(&env, Permission::PlaylistRead);
    let admin_router = axum::Router::new()
        .nest("/api/v1", admin_music_api_register_with_permissions(&env.state))
        .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
        .with_state(Arc::clone(&env.state));
    let stream_uri = format!("/api/v1/admin/music/musiconly/tracks/{}/stream-url", env.ids.abbey_one);
    for uri in ["/api/v1/admin/music/musiconly/songs".to_string(), stream_uri] {
        let request = Request::builder()
            .method("GET")
            .uri(&uri)
            .header("Authorization", format!("Bearer {reader}"))
            .body(Body::empty())
            .expect("request builds");
        let response = admin_router.clone().oneshot(request).await.expect("router answers");
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        assert_eq!(header_text(response.headers(), "cache-control").as_deref(), Some("private, no-store"), "{uri}");
    }
}

#[tokio::test]
async fn music_permission_rejections_carry_private_no_store() {
    let env = setup_env().await;
    let admin_router = axum::Router::new()
        .nest("/api/v1", admin_music_api_register_with_permissions(&env.state))
        .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
        .with_state(Arc::clone(&env.state));
    let uri = "/api/v1/admin/music/musiconly/songs";

    let request = Request::builder().method("GET").uri(uri).body(Body::empty()).expect("request builds");
    let response = admin_router.clone().oneshot(request).await.expect("router answers");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        header_text(response.headers(), "cache-control").as_deref(),
        Some("private, no-store"),
        "an unauthenticated rejection must not be shared-cacheable"
    );

    let denied = admin_token(&env, Permission::LibraryRead);
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .header("Authorization", format!("Bearer {denied}"))
        .body(Body::empty())
        .expect("request builds");
    let response = admin_router.oneshot(request).await.expect("router answers");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        header_text(response.headers(), "cache-control").as_deref(),
        Some("private, no-store"),
        "a permission rejection must not be shared-cacheable"
    );
}

#[tokio::test]
async fn account_state_io_failure_answers_500_on_web_routes() {
    let env = setup_env().await;
    let ids = &env.ids;
    write_catalog(&env.state, "empty", std::slice::from_ref(&ids.alpha));
    // A directory where the account database belongs: the cold
    // load fails with an Io error before anything commits.
    let stem = tuliprox_core::model::music_state_stem("music:nora-id");
    #[allow(clippy::used_underscore_binding)]
    let db_dir = env._dir.path().join("subsonic").join("users").join(format!("{stem}.db"));
    std::fs::create_dir_all(&db_dir).expect("database path is a directory");
    let (status, body) =
        call_jwt(&env.state, &env.nora, "PUT", &format!("/api/v1/me/music/star/track/{}", ids.alpha), None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "internal_error" }));
}

#[tokio::test]
async fn admin_music_api_serves_the_exact_catalog_of_music_only_and_mixed_targets() {
    let env = setup_env().await;
    let reader = admin_token(&env, Permission::PlaylistRead);
    let expected_albums = vec![env.ids.abbey_album.clone(), env.ids.middle_album.clone(), env.ids.zoo_album.clone()];

    for target in ["musiconly", "main"] {
        let (status, body) =
            get_admin(&env.state, Some(&reader), &format!("/api/v1/admin/music/{target}/albums")).await;
        assert_eq!(status, StatusCode::OK, "{target}: {body}");
        assert_eq!(item_ids(&body), expected_albums, "{target}");
        assert_eq!(body["total"], 3, "{target}");

        let (status, body) =
            get_admin(&env.state, Some(&reader), &format!("/api/v1/admin/music/{target}/songs?sort=title")).await;
        assert_eq!(status, StatusCode::OK, "{target}: {body}");
        assert_eq!(
            titles(body["items"].as_array().expect("items array")),
            vec!["Abbey One", "Abbey Two", "Alpha Song", "Middle Song", "Zulu Song"],
            "{target}"
        );

        let (status, body) = get_admin(
            &env.state,
            Some(&reader),
            &format!("/api/v1/admin/music/{target}/albums/{}", env.ids.abbey_album),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{target}: {body}");
        let track_ids: Vec<String> = body["tracks"]
            .as_array()
            .expect("tracks array")
            .iter()
            .map(|track| track["id"].as_str().expect("track id").to_string())
            .collect();
        assert_eq!(track_ids, vec![env.ids.abbey_one.clone(), env.ids.abbey_two.clone()], "{target}");
        assert!(!body["album"]["starred"].as_bool().expect("starred flag"), "{target} ships no user stars");
        assert_eq!(body["album"]["rating"], 0, "{target}");

        let (status, body) =
            get_admin(&env.state, Some(&reader), &format!("/api/v1/admin/music/{target}/search?q=abbey")).await;
        assert_eq!(status, StatusCode::OK, "{target}: {body}");
        let search_album_ids: Vec<String> = body["albums"]
            .as_array()
            .expect("search albums array")
            .iter()
            .map(|album| album["id"].as_str().expect("album id").to_string())
            .collect();
        assert_eq!(search_album_ids, vec![env.ids.abbey_album.clone()], "{target}");

        let (status, body) = get_admin(&env.state, Some(&reader), &format!("/api/v1/admin/music/{target}/home")).await;
        assert_eq!(status, StatusCode::OK, "{target}: {body}");
        let recent_ids: Vec<String> = body["recently_added"]
            .as_array()
            .expect("recently added array")
            .iter()
            .map(|album| album["id"].as_str().expect("album id").to_string())
            .collect();
        assert_eq!(recent_ids, expected_albums.iter().rev().cloned().collect::<Vec<_>>(), "{target}");
        assert_eq!(body["quick_picks"].as_array().expect("quick picks").len(), 0, "{target} has no play history");
        let genre_names: Vec<&str> = body["genres"]
            .as_array()
            .expect("genres")
            .iter()
            .map(|g| g["name"].as_str().expect("genre name"))
            .collect();
        assert_eq!(genre_names, vec!["Jazz", "Rock", "Pop"], "{target}");

        let (status, body) =
            get_admin(&env.state, Some(&reader), &format!("/api/v1/admin/music/{target}/playlists")).await;
        assert_eq!(status, StatusCode::OK, "{target}: {body}");
        assert_eq!(body["total"], 0, "{target} owns no playlists");
    }
}

#[tokio::test]
async fn admin_music_api_answers_404_without_music_and_rejects_non_admin_tokens() {
    let env = setup_env().await;
    let reader = admin_token(&env, Permission::PlaylistRead);

    for target in ["plain", "nosuchtarget"] {
        let (status, body) =
            get_admin(&env.state, Some(&reader), &format!("/api/v1/admin/music/{target}/albums")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{target}: {body}");
        assert_eq!(body["error"], "music_not_available", "{target}");
    }

    let (status, _) = get_admin(&env.state, None, "/api/v1/admin/music/musiconly/albums").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "no token");

    let (status, _) = get_admin(&env.state, Some(&env.alice), "/api/v1/admin/music/musiconly/albums").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "api user token without playlist read");

    let epg_only = admin_token(&env, Permission::EpgRead);
    let (status, _) = get_admin(&env.state, Some(&epg_only), "/api/v1/admin/music/musiconly/albums").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "epg read alone");
}

#[tokio::test]
async fn web_ui_music_serves_without_a_subsonic_block_while_rest_answers_404() {
    let env = setup_env().await;
    assert!(env.state.app_config.config.load().subsonic.is_none(), "the fixture carries no subsonic block");

    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/albums").await;
    assert_eq!(status, StatusCode::OK, "web ui music: {body}");
    assert_eq!(body["total"], 3);

    let rest_router = crate::api::endpoints::music::subsonic::subsonic_api_register()
        .with_state(Arc::clone(&env.state))
        .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
    let request = Request::builder()
        .method("GET")
        .uri("/rest/ping.view?u=alice&t=00&s=x&v=1.16.1&c=tester&f=json")
        .body(Body::empty())
        .expect("request builds");
    let response = rest_router.oneshot(request).await.expect("router answers");
    assert_eq!(response.status(), StatusCode::NOT_FOUND, "rest stays off without the switch");
}
