use super::*;

#[tokio::test]
async fn radio_list_and_token_route_follow_target_visibility() {
    use http_body_util::BodyExt as _;
    let env = setup_env().await;
    persist_radio_station(&env.state, "main", "Jazz").await;
    persist_radio_station(&env.state, "other", "Blues").await;

    let jazz_id = shared::model::radio_station_id("test-radio", "Jazz");
    let blues_id = shared::model::radio_station_id("test-radio", "Blues");
    let station_config = tuliprox_core::model::RadioStation {
        name: Arc::from("Jazz"),
        logo: None,
        filter: None,
        order: shared::model::RadioOrder::Shuffle,
        format: shared::model::RadioFormat::Mp3,
        bitrate_kbps: 192,
        idle: shared::model::RadioIdle::KeepRunning,
        ..Default::default()
    };
    let pipeline = env.state.radio.register_fake_station_for_test(&jazz_id, station_config).await;
    env.state
        .radio
        .seed_catalog_for_test(vec![crate::api::model::RadioTrack {
            candidate_id: "track-1".to_string(),
            path: std::path::PathBuf::from("/music/song.mp3"),
            artist: "Pink Floyd".to_string(),
            title: "Time".to_string(),
            album: "Dark Side".to_string(),
            album_artist: "Pink Floyd".to_string(),
            genre: "Rock".to_string(),
            cover_url: Some("/api/v1/library/thumbnail/track-1".to_string()),
            duration_ms: 3_600_000,
            track_no: Some(1),
        }])
        .await;

    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/radio").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stations = body.as_array().expect("station array");
    assert_eq!(stations.len(), 1, "{body}");
    let station = &stations[0];
    assert_eq!(station["id"], jazz_id);
    assert_eq!(station["name"], "Jazz");
    assert_eq!(station["logo"], serde_json::Value::Null);
    let now_playing = &station["now_playing"];
    assert_eq!(now_playing["artist"], "Pink Floyd");
    assert_eq!(now_playing["title"], "Time");
    assert_eq!(now_playing["cover_url"], "/api/v1/library/thumbnail/track-1");
    assert_eq!(now_playing["duration"], 3_600_000);
    let started_at = now_playing["started_at"].as_i64().expect("started_at");
    assert!(started_at > 0 && started_at <= now_ms(), "started_at is the playout item start: {started_at}");
    let stream_url = station["stream_url"].as_str().expect("stream url");
    let prefix =
        format!("/api/v1/music/radio/{}?s={}&token=", encode_path_segment(&jazz_id), subject_handle("music:alice-id"));
    assert!(stream_url.starts_with(&prefix), "bound radio url: {stream_url}");
    let token_value = &stream_url[prefix.len()..];
    assert!(
        verify_bound_access_token(
            token_value,
            &env.state.app_config.access_token_secret,
            scope::RADIO_STREAM,
            "music:alice-id",
            &jazz_id,
        ),
        "token binds the music key and station"
    );

    let (status, body) = get(&env.state, &env.mallory, "/api/v1/me/music/radio").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stations = body.as_array().expect("station array");
    assert_eq!(stations.len(), 1, "{body}");
    assert_eq!(stations[0]["id"], blues_id);
    assert_eq!(stations[0]["name"], "Blues");
    assert_eq!(stations[0]["now_playing"], serde_json::Value::Null);

    let (status, body) = get(&env.state, &env.carol, "/api/v1/me/music/radio").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "music_not_available" }));

    // Token route: a valid token streams the station.
    let alice_handle = subject_handle("music:alice-id");
    let valid_uri =
        format!("/api/v1/music/radio/{}?s={alice_handle}&token={token_value}", encode_path_segment(&jazz_id));
    let request = Request::builder().method("GET").uri(&valid_uri).body(Body::empty()).expect("request builds");
    let response = media_router(&env.state).oneshot(request).await.expect("router answers");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("content-type").unwrap(), "audio/mpeg");
    assert_eq!(response.headers().get("icy-name").unwrap(), "Jazz");
    let mut body_stream = response.into_body();
    let first_frame = tokio::time::timeout(std::time::Duration::from_secs(5), body_stream.frame()).await;
    let frame = first_frame.expect("frame arrives").expect("frame present").expect("frame reads");
    let data = frame.into_data().expect("data frame");
    assert!(!data.is_empty(), "station audio flows");
    assert_eq!(pipeline.starts(), 1);
    drop(body_stream);

    // 401 matrix: missing, garbage, other-station, and foreign-subject tokens.
    let (status, _, _) =
        call_media(&env.state, &format!("/api/v1/music/radio/{}?s={alice_handle}", encode_path_segment(&jazz_id)), &[])
            .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "missing token");
    let (status, _, _) = call_media(
        &env.state,
        &format!("/api/v1/music/radio/{}?s={alice_handle}&token=garbage", encode_path_segment(&jazz_id)),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "garbage token");
    let blues_token = create_bound_access_token(
        &env.state.app_config.access_token_secret,
        3600,
        scope::RADIO_STREAM,
        "music:alice-id",
        &blues_id,
    );
    let (status, _, _) = call_media(
        &env.state,
        &format!("/api/v1/music/radio/{}?s={alice_handle}&token={blues_token}", encode_path_segment(&jazz_id)),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "token minted for another station");
    let mallory_handle = subject_handle("music:mallory-id");
    let (status, _, _) = call_media(
        &env.state,
        &format!("/api/v1/music/radio/{}?s={mallory_handle}&token={token_value}", encode_path_segment(&jazz_id)),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "foreign subject token");

    // 403: a correctly minted token for a station outside the user target.
    let (status, _, _) = call_media(
        &env.state,
        &format!("/api/v1/music/radio/{}?s={alice_handle}&token={blues_token}", encode_path_segment(&blues_id)),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "station invisible in the user target");
}

#[tokio::test]
async fn head_on_music_radio_returns_headers_without_starting_encoder_or_taking_slot() {
    use http_body_util::BodyExt as _;
    let env = setup_env().await;
    persist_radio_station(&env.state, "main", "Jazz").await;
    let jazz_id = shared::model::radio_station_id("test-radio", "Jazz");
    let station_config = tuliprox_core::model::RadioStation {
        name: Arc::from("Jazz"),
        logo: None,
        filter: None,
        order: shared::model::RadioOrder::Shuffle,
        format: shared::model::RadioFormat::Aac,
        bitrate_kbps: 192,
        idle: shared::model::RadioIdle::KeepRunning,
        ..Default::default()
    };
    let pipeline = env.state.radio.register_fake_station_for_test(&jazz_id, station_config).await;
    env.state
        .radio
        .seed_catalog_for_test(vec![crate::api::model::RadioTrack {
            candidate_id: "track-1".to_string(),
            path: std::path::PathBuf::from("/music/song.mp3"),
            artist: "Pink Floyd".to_string(),
            title: "Time".to_string(),
            album: "Dark Side".to_string(),
            album_artist: "Pink Floyd".to_string(),
            genre: "Rock".to_string(),
            cover_url: Some("/api/v1/library/thumbnail/track-1".to_string()),
            duration_ms: 3_600_000,
            track_no: Some(1),
        }])
        .await;

    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/radio").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stream_url = body[0]["stream_url"].as_str().expect("stream url").to_string();

    let request = Request::builder().method(Method::HEAD).uri(&stream_url).body(Body::empty()).expect("request");
    let response = media_router(&env.state).oneshot(request).await.expect("router answers");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("content-type").unwrap(), "audio/aac");
    assert_eq!(response.headers().get("icy-name").unwrap(), "Jazz");
    assert_eq!(response.headers().get("icy-metaint"), None);
    assert_eq!(response.headers().get("referrer-policy").unwrap(), "no-referrer");
    assert!(response.headers().get("cache-control").unwrap().to_str().unwrap().contains("private"));
    let bytes = response.into_body().collect().await.expect("body reads").to_bytes();
    assert!(bytes.is_empty(), "HEAD body must be empty");
    assert_eq!(pipeline.starts(), 0, "HEAD must not start station encoder");
    assert_eq!(env.state.active_users.user_connections("alice").await, 0, "HEAD must take no slot");

    let icy_req = Request::builder()
        .method(Method::HEAD)
        .uri(&stream_url)
        .header("Icy-MetaData", "1")
        .body(Body::empty())
        .expect("request");
    let icy_resp = media_router(&env.state).oneshot(icy_req).await.expect("router answers");
    assert_eq!(icy_resp.status(), StatusCode::OK);
    assert_eq!(icy_resp.headers().get("icy-metaint").unwrap(), "16000");
    assert_eq!(pipeline.starts(), 0);

    // Admin radio HEAD also returns headers without starting the encoder.
    let reader = admin_token(&env, Permission::PlaylistRead);
    let (status, admin_radio) = get_admin(&env.state, Some(&reader), "/api/v1/admin/music/main/radio").await;
    assert_eq!(status, StatusCode::OK, "{admin_radio}");
    let admin_stream_url = admin_radio[0]["stream_url"].as_str().expect("admin stream url");
    let admin_head =
        Request::builder().method(Method::HEAD).uri(admin_stream_url).body(Body::empty()).expect("request");
    let admin_resp = media_router(&env.state).oneshot(admin_head).await.expect("router answers");
    assert_eq!(admin_resp.status(), StatusCode::OK);
    assert_eq!(admin_resp.headers().get("content-type").unwrap(), "audio/aac");
    assert_eq!(admin_resp.headers().get("icy-name").unwrap(), "Jazz");
    assert_eq!(admin_resp.headers().get("referrer-policy").unwrap(), "no-referrer");
    assert!(admin_resp.headers().get("cache-control").unwrap().to_str().unwrap().contains("private"));
    assert_eq!(pipeline.starts(), 0, "admin HEAD must not start station encoder");
}
