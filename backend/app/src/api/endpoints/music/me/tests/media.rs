use super::*;

#[test]
fn decode_path_segment_rejects_a_plus_sign_in_an_escape() {
    assert_eq!(decode_path_segment("%+1"), "%+1");
    assert_eq!(decode_path_segment("%41"), "A");
    assert_eq!(decode_path_segment("a+b"), "a+b");
}

/// Six tracks: Abbey (Alpha Artist, Jazz, 1969, created 100),
/// Zoo (Beta Band, Rock, 1975, created 400), Middle (Solo,
/// Pop, 2000, created 300) and one other-target track.

#[tokio::test]
async fn stream_url_mints_a_bound_token_and_the_media_route_serves_ranges() {
    let env = setup_env().await;
    write_media_files(&env);
    let id = &env.ids.abbey_one;
    let (status, body) = get(&env.state, &env.alice, &format!("/api/v1/me/music/tracks/{id}/stream-url")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["expires_in"], 3600, "100 seconds plus 1800 clamps to the 3600 floor");
    let url = body["url"].as_str().expect("stream url").to_string();
    let alice_handle = subject_handle("music:alice-id");
    let prefix = format!("/api/v1/music/stream/{id}?s={alice_handle}&token=");
    assert!(url.starts_with(&prefix), "media url under the api base carries the subject handle: {url}");
    assert_eq!(url.len() - prefix.len(), 84, "bound token length: {url}");

    let (status, body) =
        get(&env.state, &env.alice, &format!("/api/v1/me/music/tracks/{id}/stream-url?format=mp3&max_bitrate=128"))
            .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let passed = body["url"].as_str().expect("stream url").to_string();
    assert!(passed.ends_with("&format=mp3&max_bitrate=128"), "format and bitrate pass through: {passed}");

    // The minted URL serves without a JWT, with the media headers.
    let (status, headers, bytes) = call_media(&env.state, &url, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, MEDIA_SONG_BYTES);
    assert_eq!(header_text(&headers, "cache-control").as_deref(), Some("private, no-cache"));
    assert_eq!(header_text(&headers, "referrer-policy").as_deref(), Some("no-referrer"));

    let (status, headers, bytes) = call_media(&env.state, &url, &[("range", "bytes=0-9")]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(header_text(&headers, "content-range").as_deref(), Some("bytes 0-9/20"));
    assert_eq!(bytes, b"0123456789");
    assert_eq!(header_text(&headers, "cache-control").as_deref(), Some("private, no-cache"), "range keeps the header");

    for (uri, code) in [
        ("/api/v1/me/music/tracks/tr-nope/stream-url".to_string(), "not_found"),
        (format!("/api/v1/me/music/tracks/{}/stream-url", env.ids.other), "not_found"),
    ] {
        let (status, body) = get(&env.state, &env.alice, &uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        assert_eq!(body, serde_json::json!({ "error": code }), "{uri}");
    }
    let (status, body) = get(&env.state, &env.carol, &format!("/api/v1/me/music/tracks/{id}/stream-url")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "music feature off: {body}");
    assert_eq!(body, serde_json::json!({ "error": "music_not_available" }));
}

#[tokio::test]
async fn stream_token_matrix_answers_exact_statuses() {
    let env = setup_env().await;
    write_media_files(&env);
    let id = &env.ids.abbey_one;
    let secret = &env.state.app_config.access_token_secret;
    let cover_token = create_cover_access_token(secret, "music:alice-id", id);
    let alice = subject_handle("music:alice-id");
    let mallory = subject_handle("music:mallory-id");
    let carol = subject_handle("music:carol-id");
    let alice_token = stream_token(&env, "music:alice-id", id);
    let cases: Vec<(String, StatusCode, serde_json::Value)> = vec![
        (
            format!("/api/v1/music/stream/{id}?s={alice}&token={cover_token}"),
            StatusCode::UNAUTHORIZED,
            serde_json::json!({ "error": "unauthorized" }),
        ),
        (
            format!(
                "/api/v1/music/stream/{id}?s={alice}&token={}",
                stream_token(&env, "music:alice-id", &env.ids.abbey_two)
            ),
            StatusCode::UNAUTHORIZED,
            serde_json::json!({ "error": "unauthorized" }),
        ),
        (
            format!("/api/v1/music/stream/{id}?s={mallory}&token={}", stream_token(&env, "music:mallory-id", id)),
            StatusCode::FORBIDDEN,
            serde_json::json!({ "error": "forbidden" }),
        ),
        (
            format!("/api/v1/music/stream/{id}?s={carol}&token={}", stream_token(&env, "music:carol-id", id)),
            StatusCode::FORBIDDEN,
            serde_json::json!({ "error": "forbidden" }),
        ),
        (
            // The right handle with another account's token never
            // verifies against the resolved account.
            format!("/api/v1/music/stream/{id}?s={alice}&token={}", stream_token(&env, "music:mallory-id", id)),
            StatusCode::UNAUTHORIZED,
            serde_json::json!({ "error": "unauthorized" }),
        ),
        (
            format!("/api/v1/music/stream/{id}?token={alice_token}"),
            StatusCode::UNAUTHORIZED,
            serde_json::json!({ "error": "unauthorized" }),
        ),
        (
            format!("/api/v1/music/stream/{id}?s=abc&token={alice_token}"),
            StatusCode::UNAUTHORIZED,
            serde_json::json!({ "error": "unauthorized" }),
        ),
        (
            format!("/api/v1/music/stream/{id}?s={}&token={alice_token}", "0".repeat(32)),
            StatusCode::UNAUTHORIZED,
            serde_json::json!({ "error": "unauthorized" }),
        ),
        (
            format!("/api/v1/music/stream/{id}?s={alice}"),
            StatusCode::UNAUTHORIZED,
            serde_json::json!({ "error": "unauthorized" }),
        ),
        (
            format!("/api/v1/music/stream/{id}?s={alice}&token=abc"),
            StatusCode::UNAUTHORIZED,
            serde_json::json!({ "error": "unauthorized" }),
        ),
        (
            format!("/api/v1/music/stream/tr-nope?s={alice}&token={}", stream_token(&env, "music:alice-id", "tr-nope")),
            StatusCode::NOT_FOUND,
            serde_json::json!({ "error": "not_found" }),
        ),
    ];
    for (uri, expected_status, expected_body) in cases {
        let (status, _, bytes) = call_media(&env.state, &uri, &[]).await;
        assert_eq!(status, expected_status, "{uri}");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("error json");
        assert_eq!(body, expected_body, "{uri}");
    }
    let expired = create_bound_access_token(secret, 1, scope::MUSIC_STREAM, "music:alice-id", id);
    // Token timestamps count whole seconds, so a wait past two
    // second boundaries always passes the one-second lifetime.
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    let (status, _, _) =
        call_media(&env.state, &format!("/api/v1/music/stream/{id}?s={alice}&token={expired}"), &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "expired token");
}

#[tokio::test]
async fn recreated_user_cannot_reuse_old_stream_tokens() {
    let env = setup_env().await;
    write_media_files(&env);
    let id = &env.ids.abbey_one;
    let old_token = stream_token(&env, "music:alice-id", id);
    let old_handle = subject_handle("music:alice-id");
    let uri = format!("/api/v1/music/stream/{id}?s={old_handle}&token={old_token}");
    let (status, _, bytes) = call_media(&env.state, &uri, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, MEDIA_SONG_BYTES);

    // Alice deleted and recreated with a new music id.
    let dto = ApiProxyConfigDto {
        user: vec![
            TargetUserDto {
                target: "main".to_string(),
                credentials: vec![
                    music_user("alice", true, Some("alice-id2")),
                    music_user("carol", false, Some("carol-id")),
                    music_user("eve", true, None),
                ],
            },
            TargetUserDto {
                target: "other".to_string(),
                credentials: vec![music_user("mallory", true, Some("mallory-id"))],
            },
            TargetUserDto { target: "empty".to_string(), credentials: vec![music_user("nora", true, Some("nora-id"))] },
        ],
        ..Default::default()
    };
    let mut api_proxy = ApiProxyConfig::from(&dto);
    for target_user in &mut api_proxy.user {
        for credentials in &mut target_user.credentials {
            Arc::make_mut(credentials).resolve_plan(&std::collections::HashMap::new());
        }
    }
    env.state.app_config.set_api_proxy(api_proxy).expect("api proxy stays valid");
    env.state.subsonic_users.seed_accounts_for_test(&[
        ("alice", Some("alice-id2")),
        ("carol", Some("carol-id")),
        ("mallory", Some("mallory-id")),
        ("nora", Some("nora-id")),
    ]);

    let (status, _, _) = call_media(&env.state, &uri, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "old handle and token subject no longer held");
    let new_token = stream_token(&env, "music:alice-id2", id);
    let new_handle = subject_handle("music:alice-id2");
    assert_ne!(new_handle, old_handle, "a recreated account carries a new handle");
    let (status, _, bytes) =
        call_media(&env.state, &format!("/api/v1/music/stream/{id}?s={new_handle}&token={new_token}"), &[]).await;
    assert_eq!(status, StatusCode::OK, "new key token serves");
    assert_eq!(bytes, MEDIA_SONG_BYTES);
}

#[tokio::test]
async fn stream_transcode_follows_the_subsonic_ffmpeg_guard() {
    let env = setup_env().await;
    if !ffmpeg_available() {
        eprintln!("ffmpeg unavailable; music transcode test skipped");
        return;
    }
    let dir = abbey_dir(&env);
    std::fs::create_dir_all(&dir).expect("album dir");
    let song_path = dir.join("01 - Abbey One.mp3");
    let generated = std::process::Command::new("ffmpeg")
        .args(["-y", "-f", "lavfi", "-i", "sine=frequency=440:duration=2", "-codec:a", "libmp3lame"])
        .arg(&song_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    assert!(generated, "sine fixture generates");
    let id = &env.ids.abbey_one;
    let token = stream_token(&env, "music:alice-id", id);
    let alice = subject_handle("music:alice-id");
    let uri = format!("/api/v1/music/stream/{id}?s={alice}&token={token}&format=mp3&max_bitrate=128");
    let (status, headers, body) = call_media(&env.state, &uri, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "content-type").as_deref(), Some("audio/mpeg"));
    assert_eq!(header_text(&headers, "accept-ranges").as_deref(), Some("none"));
    assert_eq!(header_text(&headers, "cache-control").as_deref(), Some("private, no-cache"));
    assert_eq!(header_text(&headers, "referrer-policy").as_deref(), Some("no-referrer"));
    assert!(body.len() > 1000, "transcoded body streams: {} bytes", body.len());
    let is_mp3 = body.starts_with(b"ID3") || (body.len() >= 2 && body[0] == 0xFF && body[1] & 0xE0 == 0xE0);
    assert!(is_mp3, "body starts with an MP3 header");
    let seek_uri =
        format!("/api/v1/music/stream/{id}?s={alice}&token={token}&format=mp3&max_bitrate=128&time_offset=1");
    let (status, _, body) = call_media(&env.state, &seek_uri, &[]).await;
    assert_eq!(status, StatusCode::OK, "time offset transcode");
    assert!(!body.is_empty(), "seeked body streams");
}

#[tokio::test]
async fn cover_serves_with_cache_headers_and_the_size_stays_unbound() {
    let env = setup_env().await;
    write_media_files(&env);
    write_cover_file(&env);
    let album = &env.ids.abbey_album;
    let secret = &env.state.app_config.access_token_secret;
    let token = create_cover_access_token(secret, "music:alice-id", album);
    let alice = subject_handle("music:alice-id");
    for size in ["300", "600", "128"] {
        let uri = format!("/api/v1/music/cover/{album}?s={alice}&size={size}&token={token}");
        let (status, headers, body) = call_media(&env.state, &uri, &[]).await;
        assert_eq!(status, StatusCode::OK, "size {size}");
        assert_eq!(header_text(&headers, "cache-control").as_deref(), Some("private, max-age=900"), "size {size}");
        assert_eq!(header_text(&headers, "referrer-policy").as_deref(), Some("no-referrer"), "size {size}");
        assert_eq!(header_text(&headers, "content-type").as_deref(), Some("image/jpeg"), "size {size}");
        assert!(!body.is_empty(), "size {size} serves bytes");
    }
    let stream_token_value = stream_token(&env, "music:alice-id", album);
    let (status, _, _) =
        call_media(&env.state, &format!("/api/v1/music/cover/{album}?s={alice}&token={stream_token_value}"), &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "stream scope opens no cover");
    let unknown_token = create_cover_access_token(secret, "music:alice-id", "al-nope");
    let (status, _, _) =
        call_media(&env.state, &format!("/api/v1/music/cover/al-nope?s={alice}&token={unknown_token}"), &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown cover id");
    let foreign_token = create_cover_access_token(secret, "music:mallory-id", album);
    let mallory = subject_handle("music:mallory-id");
    let (status, _, _) =
        call_media(&env.state, &format!("/api/v1/music/cover/{album}?s={mallory}&token={foreign_token}"), &[]).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "cover outside the token user target");
}

#[tokio::test]
async fn cover_urls_in_dtos_bind_the_viewer_key() {
    let env = setup_env().await;
    let secret = &env.state.app_config.access_token_secret;
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body["items"].as_array().expect("items");
    let first_url = items[0]["cover_url"].as_str().expect("track cover url").to_string();
    let alice_handle = subject_handle("music:alice-id");
    let prefix = format!("/api/v1/music/cover/{}?s={alice_handle}&size=300&token=", env.ids.abbey_album);
    assert!(first_url.starts_with(&prefix), "track cover url: {first_url}");
    let token = &first_url[prefix.len()..];
    assert_eq!(token.len(), 84);
    assert!(verify_bound_access_token(token, secret, scope::MUSIC_COVER, "music:alice-id", &env.ids.abbey_album));
    assert!(!verify_bound_access_token(token, secret, scope::MUSIC_COVER, "music:mallory-id", &env.ids.abbey_album));
    let middle = items.iter().find(|item| item["id"] == env.ids.middle).expect("middle item");
    assert_eq!(middle["cover_url"], serde_json::Value::Null, "no cover, no url");

    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/albums").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let abbey = body["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|item| item["id"] == env.ids.abbey_album)
        .expect("abbey album")
        .clone();
    assert!(abbey["cover_url"].as_str().expect("album cover url").starts_with(&prefix), "album cover url");

    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/artists").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["items"][0].get("cover_url").is_some(), "artist dto carries the field");

    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let playlists = body["items"].as_array().expect("items");
    for playlist_id in ["pl-mine", "pl-public"] {
        let playlist = playlists.iter().find(|item| item["id"] == playlist_id).expect("playlist");
        let url = playlist["cover_url"].as_str().expect("playlist cover url");
        assert!(url.starts_with(&prefix), "{playlist_id} cover url: {url}");
    }
}

#[tokio::test]
async fn prefixed_mount_mints_stream_and_cover_urls_under_the_prefix() {
    let env = setup_env().await;
    let prefixed = axum::Router::new()
        .merge(crate::api::endpoints::me_player_api::me_player_api_register("/me/musicbox"))
        .nest("/me/musicbox/api/v1", music_media_api_register(axum::Router::new()))
        .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
        .with_state(Arc::clone(&env.state));
    let call = |uri: String, token: String, body: Option<serde_json::Value>| {
        let prefixed = prefixed.clone();
        async move {
            let mut builder =
                Request::builder().method("GET").uri(uri).header("Authorization", format!("Bearer {token}"));
            if body.is_some() {
                builder = builder.header("Content-Type", "application/json");
            }
            let request = builder
                .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))
                .expect("request builds");
            let response = prefixed.oneshot(request).await.expect("router answers");
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 10_000_000).await.expect("body reads");
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
            (status, value)
        }
    };
    let (status, body) =
        call(format!("/me/musicbox/api/v1/me/music/tracks/{}/stream-url", env.ids.abbey_one), env.alice.clone(), None)
            .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stream_url = body["url"].as_str().expect("stream url").to_string();
    assert!(
        stream_url.starts_with(&format!("/me/musicbox/api/v1/music/stream/{}", env.ids.abbey_one)),
        "stream url keeps the prefix: {stream_url}"
    );
    let (status, body) = call("/me/musicbox/api/v1/me/music/songs".to_string(), env.alice.clone(), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let cover_url = body["items"][0]["cover_url"].as_str().expect("cover url").to_string();
    assert!(
        cover_url.starts_with(&format!("/me/musicbox/api/v1/music/cover/{}", env.ids.abbey_album)),
        "cover url keeps the prefix: {cover_url}"
    );
}

#[tokio::test]
async fn prefixed_admin_mount_mints_stream_and_cover_urls_under_the_prefix() {
    let env = setup_env().await;
    let reader = admin_token(&env, Permission::PlaylistRead);
    let prefixed = axum::Router::new()
        .merge(axum::Router::new().nest("/me/musicbox/api/v1", admin_music_api_register_with_permissions(&env.state)))
        .nest("/me/musicbox/api/v1", music_media_api_register(axum::Router::new()))
        .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
        .with_state(Arc::clone(&env.state));
    let call = |uri: String| {
        let prefixed = prefixed.clone();
        let reader = reader.clone();
        async move {
            let request = Request::builder()
                .method("GET")
                .uri(uri)
                .header("Authorization", format!("Bearer {reader}"))
                .body(Body::empty())
                .expect("request builds");
            let response = prefixed.oneshot(request).await.expect("router answers");
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 10_000_000).await.expect("body reads");
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
            (status, value)
        }
    };
    let (status, body) =
        call(format!("/me/musicbox/api/v1/admin/music/musiconly/tracks/{}/stream-url", env.ids.abbey_one)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stream_url = body["url"].as_str().expect("stream url").to_string();
    assert!(
        stream_url.starts_with(&format!("/me/musicbox/api/v1/admin-music/stream/{}", env.ids.abbey_one)),
        "admin stream url keeps the prefix: {stream_url}"
    );
    let (status, body) = call("/me/musicbox/api/v1/admin/music/musiconly/songs?sort=title".to_string()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let cover_url = body["items"][0]["cover_url"].as_str().expect("cover url").to_string();
    assert!(
        cover_url.starts_with("/me/musicbox/api/v1/admin-music/cover/"),
        "admin cover url keeps the prefix: {cover_url}"
    );
}

#[tokio::test]
async fn media_token_rejected_when_credentials_moved_to_a_new_key_before_handle_sync() {
    let env = setup_env().await;
    write_media_files(&env);
    write_cover_file(&env);
    let id = &env.ids.abbey_one;
    let handle = subject_handle("music:alice-id");
    let stream_uri = format!("/api/v1/music/stream/{id}?s={handle}&token={}", stream_token(&env, "music:alice-id", id));
    let (status, _, _) = call_media(&env.state, &stream_uri, &[]).await;
    assert_eq!(status, StatusCode::OK, "unchanged key serves");
    let dto = ApiProxyConfigDto {
        user: vec![
            TargetUserDto {
                target: "main".to_string(),
                credentials: vec![
                    music_user("alice", true, Some("alice-id2")),
                    music_user("carol", false, Some("carol-id")),
                    music_user("eve", true, None),
                ],
            },
            TargetUserDto {
                target: "other".to_string(),
                credentials: vec![music_user("mallory", true, Some("mallory-id"))],
            },
            TargetUserDto { target: "empty".to_string(), credentials: vec![music_user("nora", true, Some("nora-id"))] },
        ],
        ..Default::default()
    };
    let mut api_proxy = ApiProxyConfig::from(&dto);
    for target_user in &mut api_proxy.user {
        for credentials in &mut target_user.credentials {
            Arc::make_mut(credentials).resolve_plan(&std::collections::HashMap::new());
        }
    }
    // The config reload publishes credentials before the handle
    // map moves: no seed sync here, so the old handle still
    // resolves while the username already carries the new key.
    env.state.app_config.set_api_proxy(api_proxy).expect("api proxy stays valid");
    let (status, _, bytes) = call_media(&env.state, &stream_uri, &[]).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "stream under the moved key");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes).expect("error json"),
        serde_json::json!({ "error": "forbidden" })
    );
    let cover_token =
        create_cover_access_token(&env.state.app_config.access_token_secret, "music:alice-id", &env.ids.abbey_album);
    let (status, _, _) = call_media(
        &env.state,
        &format!("/api/v1/music/cover/{}?s={handle}&token={cover_token}", env.ids.abbey_album),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "cover under the moved key");
}

#[test]
fn stream_media_headers_keep_the_downstream_cache_policy() {
    let mut ranged = Response::new(Body::empty());
    ranged.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    apply_stream_media_headers(&mut ranged);
    assert_eq!(header_text(ranged.headers(), "cache-control").as_deref(), Some("private, no-cache"));
    assert_eq!(header_text(ranged.headers(), "referrer-policy").as_deref(), Some("no-referrer"));
    let mut busy = Response::new(Body::empty());
    busy.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    busy.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
    apply_stream_media_headers(&mut busy);
    assert_eq!(header_text(busy.headers(), "cache-control").as_deref(), Some("no-store"));
    assert_eq!(header_text(busy.headers(), "retry-after").as_deref(), Some("5"));
    let mut bare = Response::new(Body::empty());
    apply_stream_media_headers(&mut bare);
    assert_eq!(header_text(bare.headers(), "cache-control").as_deref(), Some("private"));
}

#[tokio::test]
async fn media_url_stops_redeeming_after_player_api_disable() {
    let env = setup_env().await;
    write_media_files(&env);
    let id = env.ids.abbey_one.clone();
    let alice = subject_handle("music:alice-id");
    let token = stream_token(&env, "music:alice-id", &id);
    let uri = format!("/api/v1/music/stream/{id}?s={alice}&token={token}");
    let (status, _, bytes) = call_media(&env.state, &uri, &[]).await;
    assert_eq!(status, StatusCode::OK, "issued url redeems while the player api is on");
    assert_eq!(&bytes[..MEDIA_SONG_BYTES.len().min(bytes.len())], MEDIA_SONG_BYTES);

    let mut alice_user = music_user("alice", true, Some("alice-id"));
    alice_user.player_features =
        Some(PlayerFeaturesDto { music: Some(true), api_enabled: Some(false), ..Default::default() });
    let dto = ApiProxyConfigDto {
        user: vec![
            TargetUserDto {
                target: "main".to_string(),
                credentials: vec![
                    alice_user,
                    music_user("carol", false, Some("carol-id")),
                    music_user("eve", true, None),
                ],
            },
            TargetUserDto {
                target: "other".to_string(),
                credentials: vec![music_user("mallory", true, Some("mallory-id"))],
            },
            TargetUserDto { target: "empty".to_string(), credentials: vec![music_user("nora", true, Some("nora-id"))] },
        ],
        ..Default::default()
    };
    let mut api_proxy = ApiProxyConfig::from(&dto);
    for target_user in &mut api_proxy.user {
        for credentials in &mut target_user.credentials {
            Arc::make_mut(credentials).resolve_plan(&std::collections::HashMap::new());
        }
    }
    env.state.app_config.set_api_proxy(api_proxy).expect("api proxy stays valid");
    let (status, _, bytes) = call_media(&env.state, &uri, &[]).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "revoked player api access stops redemption");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("error json");
    assert_eq!(body, serde_json::json!({ "error": "forbidden" }));
}

#[test]
fn admin_media_params_accept_long_target_names_and_default_the_local_issuer() {
    let long_target = "t".repeat(300);
    let params = subsonic_params(&[("s", &long_target), ("token", "tok")]);
    assert_eq!(admin_media_params(&params), Some((long_target.clone(), "local".to_string(), "tok".to_string())));
    let params = subsonic_params(&[("s", &long_target), ("u", "alice"), ("token", "tok")]);
    assert_eq!(admin_media_params(&params), Some((long_target, "alice".to_string(), "tok".to_string())));
    let params = subsonic_params(&[("token", "tok")]);
    assert_eq!(admin_media_params(&params), None);
}

#[tokio::test]
async fn admin_media_token_of_a_deleted_issuer_no_longer_resolves() {
    let env = setup_env().await;
    let secret = &env.state.app_config.access_token_secret;
    let ghost_subject = admin_music_subject("musiconly", "user:ghost-user");
    let ghost_token = create_bound_access_token(secret, 3600, scope::ADMIN_MUSIC_COVER, &ghost_subject, "cover-1");
    let denied = resolve_admin_media_user(
        &env.state,
        "musiconly",
        "user:ghost-user",
        &ghost_token,
        scope::ADMIN_MUSIC_COVER,
        "cover-1",
    )
    .await;
    assert_eq!(denied.err().map(|response| response.status()), Some(StatusCode::FORBIDDEN));

    let local_subject = admin_music_subject("musiconly", ADMIN_LOCAL_ISSUER);
    let local_token = create_bound_access_token(secret, 3600, scope::ADMIN_MUSIC_COVER, &local_subject, "cover-1");
    let resolved = resolve_admin_media_user(
        &env.state,
        "musiconly",
        ADMIN_LOCAL_ISSUER,
        &local_token,
        scope::ADMIN_MUSIC_COVER,
        "cover-1",
    )
    .await;
    assert!(resolved.is_ok(), "local-mode tokens keep resolving without an account");

    let wrong_issuer = resolve_admin_media_user(
        &env.state,
        "musiconly",
        "user:ghost-user",
        &local_token,
        scope::ADMIN_MUSIC_COVER,
        "cover-1",
    )
    .await;
    assert_eq!(
        wrong_issuer.err().map(|response| response.status()),
        Some(StatusCode::UNAUTHORIZED),
        "a token minted for another issuer must not verify"
    );
}

#[test]
fn authenticated_local_username_is_not_the_local_mode_issuer() {
    let claims = Extension(crate::api::auth_middleware::VerifiedClaims(shared::model::Claims {
        username: "local".to_string(),
        iss: "test".to_string(),
        iat: 0,
        exp: 0,
        roles: shared::model::RoleSet::default(),
        permissions: shared::model::PermissionSet::default(),
        pwd_version: 0,
        subject_id: None,
        permission_schema_version: 0,
        opened_by: None,
    }));
    assert_eq!(
        admin_issuer_name(Some(&claims)),
        "user:local",
        "an authenticated account named local carries the user issuer kind"
    );
    assert_eq!(admin_issuer_name(None), ADMIN_LOCAL_ISSUER, "no-auth setup keeps the local issuer kind");
}

#[tokio::test]
async fn admin_media_token_of_an_authenticated_local_user_needs_the_live_grant() {
    let env = setup_env().await;
    let secret = &env.state.app_config.access_token_secret;
    let subject = admin_music_subject("musiconly", "user:local");
    let token = create_bound_access_token(secret, 3600, scope::ADMIN_MUSIC_COVER, &subject, "cover-1");
    let denied =
        resolve_admin_media_user(&env.state, "musiconly", "user:local", &token, scope::ADMIN_MUSIC_COVER, "cover-1")
            .await;
    assert_eq!(
        denied.err().map(|response| response.status()),
        Some(StatusCode::FORBIDDEN),
        "no live account named local holds PlaylistRead, so the token must not resolve"
    );
}

#[tokio::test]
async fn admin_and_user_media_tokens_do_not_cross() {
    let env = setup_env().await;
    write_media_files(&env);
    write_cover_file(&env);
    let reader = admin_token(&env, Permission::PlaylistRead);

    let stream_url_of = |url: &str| url.to_string();
    let (status, body) = get_admin(
        &env.state,
        Some(&reader),
        &format!("/api/v1/admin/music/musiconly/tracks/{}/stream-url", env.ids.abbey_one),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "admin stream-url: {body}");
    let admin_url = stream_url_of(body["url"].as_str().expect("admin stream url"));
    assert!(admin_url.starts_with("/api/v1/admin-music/stream/"), "{admin_url}");
    assert!(admin_url.contains("s=musiconly"), "{admin_url}");

    let (status, _, bytes) = call_media(&env.state, &admin_url, &[]).await;
    assert_eq!(status, StatusCode::OK, "admin token on the admin route");
    assert_eq!(bytes, MEDIA_SONG_BYTES);

    let (status, user_body) =
        get(&env.state, &env.alice, &format!("/api/v1/me/music/tracks/{}/stream-url", env.ids.abbey_one)).await;
    assert_eq!(status, StatusCode::OK, "user stream-url: {user_body}");
    let user_url = user_body["url"].as_str().expect("user stream url").to_string();
    assert!(user_url.starts_with("/api/v1/music/stream/"), "{user_url}");

    let user_token_on_admin = admin_url.split('?').next().expect("admin path").to_string()
        + "?"
        + user_url.split('?').nth(1).expect("user query");
    let (status, _, _) = call_media(&env.state, &user_token_on_admin, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "user token on the admin stream route");

    let admin_token_on_user = user_url.split('?').next().expect("user path").to_string()
        + "?"
        + admin_url.split('?').nth(1).expect("admin query");
    let (status, _, _) = call_media(&env.state, &admin_token_on_user, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "admin token on the user stream route");

    let (status, albums) = get_admin(&env.state, Some(&reader), "/api/v1/admin/music/musiconly/albums").await;
    assert_eq!(status, StatusCode::OK, "admin albums: {albums}");
    let abbey = albums["items"]
        .as_array()
        .expect("items array")
        .iter()
        .find(|item| item["id"] == env.ids.abbey_album)
        .expect("abbey album");
    let admin_cover = abbey["cover_url"].as_str().expect("admin cover url").to_string();
    assert!(admin_cover.starts_with("/api/v1/admin-music/cover/"), "{admin_cover}");
    let (status, _, bytes) = call_media(&env.state, &admin_cover, &[]).await;
    assert_eq!(status, StatusCode::OK, "admin cover token on the admin route");
    assert_eq!(&bytes[..4], &[0xFF, 0xD8, 0xFF, 0xE0]);

    let (status, user_albums) = get(&env.state, &env.alice, "/api/v1/me/music/albums").await;
    assert_eq!(status, StatusCode::OK, "user albums: {user_albums}");
    let user_abbey = user_albums["items"]
        .as_array()
        .expect("items array")
        .iter()
        .find(|item| item["id"] == env.ids.abbey_album)
        .expect("abbey album");
    let user_cover = user_abbey["cover_url"].as_str().expect("user cover url").to_string();
    let user_cover_on_admin = admin_cover.split('?').next().expect("admin cover path").to_string()
        + "?"
        + user_cover.split('?').nth(1).expect("user cover query");
    let (status, _, _) = call_media(&env.state, &user_cover_on_admin, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "user cover token on the admin cover route");
}
