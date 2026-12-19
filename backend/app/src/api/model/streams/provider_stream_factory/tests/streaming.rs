use super::*;

#[test]
fn test_provider_stream_factory_options_propagate_buffer_max_bytes() {
    let addr = "127.0.0.1:8080".parse().unwrap();
    let stream_url = Url::parse("http://example.com/stream").unwrap();
    let stream_options = StreamOptions {
        stream_retry: true,
        buffer_enabled: true,
        buffer_size: 1024,
        buffer_max_bytes: 4096,
        buffer_clusters: None,
        pipe_provider_stream: false,
        response_mode: StreamResponseMode::Stream,
    };
    let req_headers = HeaderMap::new();
    let options = ProviderStreamFactoryOptions::new(&ProviderStreamFactoryParams {
        addr,
        item_type: PlaylistItemType::Live,
        share_stream: false,
        stream_options: &stream_options,
        stream_url: &stream_url,
        req_headers: &req_headers,
        input_headers: None,
        session_headers: None,
        disabled_headers: None,
        default_user_agent: None,
        username: None,
        client_ip: None,
        stream_channel: None,
        connect_failure_stage: None,
        content_representation: ProviderContentRepresentationMode::PreserveOrigin,
        plugin_headers: None,
    });
    assert_eq!(options.get_buffer_max_bytes(), 4096);
    assert_eq!(options.get_buffer_size(), 1024);
}

fn buffer_selection_options(
    item_type: PlaylistItemType,
    channel_cluster: XtreamCluster,
    clusters: Option<ClusterFlags>,
) -> ProviderStreamFactoryOptions {
    let addr = "127.0.0.1:8080".parse().unwrap();
    let stream_url = Url::parse("http://example.com/movie/1.m3u8").unwrap();
    let stream_options = StreamOptions {
        stream_retry: false,
        buffer_enabled: true,
        buffer_size: 1024,
        buffer_max_bytes: 0,
        buffer_clusters: clusters,
        pipe_provider_stream: false,
        response_mode: StreamResponseMode::HlsResource,
    };
    let req_headers = HeaderMap::new();
    let channel = StreamChannel {
        target_id: 1,
        virtual_id: 77,
        group_virtual_id: None,
        provider_id: 3,
        input_name: "input-a".intern(),
        item_type,
        cluster: channel_cluster,
        group: "Movies".intern(),
        title: "Example".intern(),
        url: "http://provider.example/movie/77.m3u8".intern(),
        shared: false,
        shared_joined_existing: None,
        shared_stream_id: None,
        technical: None,
        epg_channel_id: None,
        epg_reference_ts: None,
        upstream_user_agent: None,
    };
    ProviderStreamFactoryOptions::new(&ProviderStreamFactoryParams {
        addr,
        item_type,
        share_stream: false,
        stream_options: &stream_options,
        stream_url: &stream_url,
        req_headers: &req_headers,
        input_headers: None,
        session_headers: None,
        disabled_headers: None,
        default_user_agent: None,
        username: None,
        client_ip: None,
        stream_channel: Some(&channel),
        connect_failure_stage: None,
        content_representation: ProviderContentRepresentationMode::PreserveOrigin,
        plugin_headers: None,
    })
}

#[test]
fn movie_hls_resource_uses_source_channel_cluster_for_buffer() {
    let vod = buffer_selection_options(PlaylistItemType::LiveHls, XtreamCluster::Video, Some(ClusterFlags::Vod));
    assert_eq!(vod.get_buffer_size(), 1024);
    assert!(should_wrap_provider_stream_in_buffer(&vod));

    let live_only = buffer_selection_options(PlaylistItemType::LiveHls, XtreamCluster::Video, Some(ClusterFlags::Live));
    assert_eq!(live_only.get_buffer_size(), 0);
    assert!(!should_wrap_provider_stream_in_buffer(&live_only));
    assert!(live_only.is_piped());
}

#[test]
fn timeshift_channel_cluster_selects_vod_buffer_for_live_item_type() {
    let vod = buffer_selection_options(PlaylistItemType::Live, XtreamCluster::Video, Some(ClusterFlags::Vod));
    assert_eq!(vod.get_buffer_size(), 1024);
    assert!(should_wrap_provider_stream_in_buffer(&vod));

    let live_only = buffer_selection_options(PlaylistItemType::Live, XtreamCluster::Video, Some(ClusterFlags::Live));
    assert_eq!(live_only.get_buffer_size(), 0);
    assert!(!should_wrap_provider_stream_in_buffer(&live_only));
}

#[test]
fn test_shared_streams_do_not_use_provider_buffer_wrapper() {
    let addr = "127.0.0.1:8080".parse().unwrap();
    let stream_url = Url::parse("http://example.com/shared.ts").unwrap();
    let req_headers = HeaderMap::new();
    let stream_options = StreamOptions {
        stream_retry: true,
        buffer_enabled: true,
        buffer_size: 1024,
        buffer_max_bytes: 0,
        buffer_clusters: None,
        pipe_provider_stream: false,
        response_mode: StreamResponseMode::Stream,
    };

    let shared_options = ProviderStreamFactoryOptions::new(&ProviderStreamFactoryParams {
        addr,
        item_type: PlaylistItemType::Live,
        share_stream: true,
        stream_options: &stream_options,
        stream_url: &stream_url,
        req_headers: &req_headers,
        input_headers: None,
        session_headers: None,
        disabled_headers: None,
        default_user_agent: None,
        username: None,
        client_ip: None,
        stream_channel: None,
        connect_failure_stage: None,
        content_representation: ProviderContentRepresentationMode::PreserveOrigin,
        plugin_headers: None,
    });

    assert!(
        !should_wrap_provider_stream_in_buffer(&shared_options),
        "shared streams must bypass provider-side BufferedStream"
    );
}

#[test]
fn test_provider_stream_factory_options_builds_connect_failed_stream_info_from_history_context() {
    let addr = "127.0.0.1:8080".parse().unwrap();
    let stream_url = Url::parse("http://example.com/stream").unwrap();
    let req_headers = HeaderMap::new();
    let stream_options = StreamOptions {
        stream_retry: true,
        buffer_enabled: true,
        buffer_size: 1024,
        buffer_max_bytes: 0,
        buffer_clusters: None,
        pipe_provider_stream: false,
        response_mode: StreamResponseMode::Stream,
    };

    let options = ProviderStreamFactoryOptions::new(&ProviderStreamFactoryParams {
        addr,
        item_type: PlaylistItemType::Live,
        share_stream: false,
        stream_options: &stream_options,
        stream_url: &stream_url,
        req_headers: &req_headers,
        input_headers: None,
        session_headers: None,
        disabled_headers: None,
        default_user_agent: None,
        username: Some("alice"),
        client_ip: Some("203.0.113.9"),
        stream_channel: Some(&StreamChannel {
            target_id: 1,
            virtual_id: 77,
            group_virtual_id: None,
            provider_id: 3,
            input_name: "input-a".intern(),
            item_type: PlaylistItemType::Live,
            cluster: XtreamCluster::Live,
            group: "News".intern(),
            title: "Example".intern(),
            url: "http://provider.example/live/77".intern(),
            shared: false,
            shared_joined_existing: None,
            shared_stream_id: None,
            technical: None,
            epg_channel_id: None,
            epg_reference_ts: None,
            upstream_user_agent: Some("Channel-UA".intern()),
        }),
        connect_failure_stage: Some(FailureStage::ProviderOpen),
        content_representation: ProviderContentRepresentationMode::PreserveOrigin,
        plugin_headers: None,
    });

    let info = options.build_connect_failed_stream_info("provider-a".intern()).expect("history context");

    assert_eq!(info.username, "alice");
    assert_eq!(info.client_ip, "203.0.113.9");
    assert_eq!(info.provider.as_ref(), "provider-a");
    assert_eq!(info.channel.input_name.as_ref(), "input-a");
    assert_eq!(info.channel.virtual_id, 77);
    assert_eq!(
        options.headers.get(reqwest::header::USER_AGENT).and_then(|value| value.to_str().ok()),
        Some("Channel-UA")
    );
}

#[test]
fn html_content_type_is_rejected_for_catchup_streams() {
    let mut headers = HeaderMap::new();
    headers.insert(reqwest::header::CONTENT_TYPE, "text/html; charset=UTF-8".parse().unwrap());

    assert!(should_reject_success_response_content_type(PlaylistItemType::Catchup, StatusCode::OK, &headers));
    assert!(should_reject_success_response_content_type(PlaylistItemType::Video, StatusCode::OK, &headers));
    assert!(should_reject_success_response_content_type(PlaylistItemType::Live, StatusCode::OK, &headers));
}

#[test]
fn html_content_type_is_allowed_for_ranged_responses() {
    let mut headers = HeaderMap::new();
    headers.insert(reqwest::header::CONTENT_TYPE, "text/html; charset=UTF-8".parse().unwrap());
    assert!(!should_reject_success_response_content_type(
        PlaylistItemType::Video,
        StatusCode::PARTIAL_CONTENT,
        &headers
    ));

    headers.insert(reqwest::header::CONTENT_RANGE, "bytes 0-1000/5000".parse().unwrap());
    assert!(!should_reject_success_response_content_type(PlaylistItemType::Video, StatusCode::OK, &headers));
}

#[test]
fn html_content_type_is_allowed_for_live_adaptive_streams() {
    let mut headers = HeaderMap::new();
    headers.insert(reqwest::header::CONTENT_TYPE, "text/html; charset=UTF-8".parse().unwrap());

    assert!(!should_reject_success_response_content_type(PlaylistItemType::LiveHls, StatusCode::OK, &headers));
    assert!(!should_reject_success_response_content_type(PlaylistItemType::LiveDash, StatusCode::OK, &headers));
}

#[tokio::test]
async fn ranged_media_labeled_text_html_streams_unchanged() {
    let mkv = vec![0x1a, 0x45, 0xdf, 0xa3, 1, 2, 3, 4];
    let (response, _) = local_response(
        StatusCode::PARTIAL_CONTENT,
        &[("content-type", "text/html; charset=UTF-8"), ("content-range", "bytes 0-7/100")],
        mkv.clone(),
    )
    .await;
    assert!(!should_reject_success_response_content_type(
        PlaylistItemType::Video,
        response.status(),
        response.headers()
    ));

    let result = prepare_provider_stream_response(
        response,
        ProviderContentRepresentationMode::PreserveOrigin,
        ProviderResponseHeadAvailability::Available,
    )
    .await;

    let Ok(response) = result else { panic!("ranged response must be accepted") };
    let body: Vec<Bytes> = response.stream.try_collect().await.unwrap();
    assert_eq!(body.concat(), mkv);
}

#[tokio::test]
async fn provider_stream_factory_captures_session_cookies_separately() {
    let (response, _) = local_response(
        StatusCode::OK,
        &[("content-type", "application/vnd.apple.mpegurl"), ("set-cookie", "sid=abc; Path=/")],
        b"#EXTM3U\nsegment.ts\n".to_vec(),
    )
    .await;

    let result = prepare_provider_stream_response(
        response,
        ProviderContentRepresentationMode::Identity,
        ProviderResponseHeadAvailability::Available,
    )
    .await;

    assert!(result.is_ok());
    if let Ok(response) = result {
        assert_eq!(response.provider_session_headers.headers.get("cookie").map(String::as_str), Some("sid=abc"));
        assert!(response.info.as_ref().is_some_and(|(headers, _, _, _)| headers
            .iter()
            .all(|(name, _)| !name.eq_ignore_ascii_case("set-cookie"))));
    }
}

fn factory_options_for_cluster_test(
    item_type: PlaylistItemType,
    retry: bool,
    clusters: Option<ClusterFlags>,
) -> ProviderStreamFactoryOptions {
    let addr = "127.0.0.1:8080".parse().unwrap();
    let stream_url = Url::parse("http://example.com/stream").unwrap();
    let req_headers = HeaderMap::new();
    let stream_options = StreamOptions {
        stream_retry: retry,
        buffer_enabled: true,
        buffer_size: 2048,
        buffer_max_bytes: 4096,
        buffer_clusters: clusters,
        pipe_provider_stream: false,
        response_mode: StreamResponseMode::Stream,
    };
    ProviderStreamFactoryOptions::new(&ProviderStreamFactoryParams {
        addr,
        item_type,
        share_stream: false,
        stream_options: &stream_options,
        stream_url: &stream_url,
        req_headers: &req_headers,
        input_headers: None,
        session_headers: None,
        disabled_headers: None,
        default_user_agent: None,
        username: None,
        client_ip: None,
        stream_channel: None,
        connect_failure_stage: None,
        content_representation: ProviderContentRepresentationMode::PreserveOrigin,
        plugin_headers: None,
    })
}

#[test]
fn buffer_without_clusters_wraps_live_vod_series_and_catchup() {
    for item_type in
        [PlaylistItemType::Live, PlaylistItemType::Video, PlaylistItemType::Series, PlaylistItemType::Catchup]
    {
        let options = factory_options_for_cluster_test(item_type, true, None);
        assert_eq!(options.get_buffer_size(), 2048, "{item_type:?}");
        assert!(should_wrap_provider_stream_in_buffer(&options), "{item_type:?}");
        assert!(!options.is_piped(), "{item_type:?}");
    }
}

#[test]
fn buffer_live_only_skips_vod_series_and_catchup() {
    let live = factory_options_for_cluster_test(PlaylistItemType::Live, false, Some(ClusterFlags::Live));
    assert_eq!(live.get_buffer_size(), 2048);
    assert!(should_wrap_provider_stream_in_buffer(&live));
    assert!(!live.is_piped());

    for item_type in [PlaylistItemType::Video, PlaylistItemType::Series, PlaylistItemType::Catchup] {
        let options = factory_options_for_cluster_test(item_type, false, Some(ClusterFlags::Live));
        assert_eq!(options.get_buffer_size(), 0, "{item_type:?}");
        assert!(!should_wrap_provider_stream_in_buffer(&options), "{item_type:?}");
        assert!(options.is_piped(), "{item_type:?} must pipe directly without retry");
    }
}

#[test]
fn buffer_vod_only_includes_catchup_and_skips_live() {
    let catchup = factory_options_for_cluster_test(PlaylistItemType::Catchup, true, Some(ClusterFlags::Vod));
    assert_eq!(catchup.get_buffer_size(), 2048);
    assert!(should_wrap_provider_stream_in_buffer(&catchup));

    let live = factory_options_for_cluster_test(PlaylistItemType::Live, true, Some(ClusterFlags::Vod));
    assert_eq!(live.get_buffer_size(), 0);
    assert!(!should_wrap_provider_stream_in_buffer(&live));
    assert!(!live.is_piped(), "retry keeps the retry wrapper, only the ring buffer is skipped");
}

#[test]
fn preserve_origin_does_not_override_accept_encoding() {
    let stream_url = Url::parse("http://provider.example/movie").unwrap();
    let mut req_headers = HeaderMap::new();
    req_headers.insert(reqwest::header::ACCEPT_ENCODING, "gzip, br".parse().unwrap());
    let options =
        test_options(ProviderContentRepresentationMode::PreserveOrigin, &stream_url, &req_headers, None, None);

    let request =
        prepare_client(&reqwest::Client::new(), &options, None, ProviderRequestCredentialState::OriginalOrigin)
            .0
            .build()
            .unwrap();

    assert_eq!(request.headers()[reqwest::header::ACCEPT_ENCODING], "gzip, br");
}
