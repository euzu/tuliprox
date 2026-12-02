use super::{publish, publish_with, response_body_text, AppState, ConfigTarget};
use crate::api::endpoints::{
    m3u_api::m3u_api_register, xmltv_api::xmltv_api_register, xtream_api::xtream_api_register,
};
use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{header, Request, StatusCode},
    Router,
};
use shared::model::{
    ApiProxyConfigDto, ApiProxyServerInfoDto, ProxyUserCredentialsDto, ShortEpgResultDto, TargetUserDto,
};
use std::{net::SocketAddr, sync::Arc};
use tower::ServiceExt;

mod failover_fallback;
mod guide_identity;
mod regressions;

fn router(app: Arc<AppState>, target: &ConfigTarget, display: Option<&str>, request: Option<&str>) -> Router {
    router_with_user_filter(app, target, display, request, None)
}

fn router_with_user_filter(
    app: Arc<AppState>,
    target: &ConfigTarget,
    display: Option<&str>,
    request: Option<&str>,
    filter: Option<&str>,
) -> Router {
    let dto = ApiProxyConfigDto {
        server: vec![ApiProxyServerInfoDto {
            name: "default".into(),
            protocol: "http".into(),
            host: "localhost".into(),
            timezone: "UTC".into(),
            ..Default::default()
        }],
        user: vec![TargetUserDto {
            target: target.name.clone(),
            credentials: vec![ProxyUserCredentialsDto {
                username: "alice".into(),
                password: "pass".into(),
                epg_timeshift: display.map(str::to_owned),
                epg_request_timeshift: request.map(str::to_owned),
                filter: filter.map(str::to_owned),
                ..Default::default()
            }],
        }],
        ..Default::default()
    };
    let mut proxy = crate::model::ApiProxyConfig::from(&dto);
    Arc::make_mut(&mut proxy.user[0].credentials[0]).resolve_plan(&std::collections::HashMap::new());
    app.app_config.set_api_proxy(proxy).unwrap();
    xtream_api_register().merge(xmltv_api_register()).merge(m3u_api_register()).with_state(app)
}

async fn send(router: &Router, mut request: Request<Body>) -> axum::response::Response {
    request.extensions_mut().insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
    router.clone().oneshot(request).await.unwrap()
}

async fn response(router: &Router, uri: &str) -> axum::response::Response {
    let request = Request::get(uri).header(header::RANGE, "bytes=4-10").body(Body::empty()).unwrap();
    send(router, request).await
}

async fn get(router: &Router, uri: &str) -> (StatusCode, String) {
    let response = response(router, uri).await;
    (response.status(), response_body_text(response).await.unwrap())
}

async fn streams(router: &Router, kind: &str) -> Vec<serde_json::Value> {
    let (status, body) =
        get(router, &format!("/player_api.php?username=alice&password=pass&action=get_{kind}_streams")).await;
    assert_eq!(status, StatusCode::OK);
    serde_json::from_str(&body).unwrap()
}

async fn table(router: &Router, vid: &str) -> ShortEpgResultDto {
    let (status, body) = get(
        router,
        &format!("/player_api.php?username=alice&password=pass&action=get_simple_data_table&stream_id={vid}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    serde_json::from_str(&body).unwrap()
}

fn replay_routes(vid: &str, start: &str) -> [String; 2] {
    let start = start.replace(' ', "%20");
    [
        format!("/timeshift/alice/pass/30/{start}/{vid}.ts"),
        format!("/timeshift.php?username=alice&password=pass&duration=30&stream={vid}.ts&start={start}"),
    ]
}

fn loopback_client() -> reqwest::Client { reqwest::Client::builder().no_proxy().build().unwrap() }

async fn assert_replay(router: &Router, vid: &str, start: &str, expected: Option<&str>) {
    for uri in replay_routes(vid, start) {
        let (status, body) = get(router, &uri).await;
        if let Some(movie_bytes) = expected {
            assert_eq!(status, StatusCode::PARTIAL_CONTENT, "{uri}");
            assert_eq!(body, movie_bytes, "{uri}");
        } else {
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        }
    }
}

#[tokio::test]
async fn vod_catchup_round_trips_shifted_table_and_xmltv_keys() {
    let dir = tempfile::tempdir().unwrap();
    let t = chrono::Utc::now().timestamp() / 60 * 60 - 7200 + 30;
    let (app, target, vid) =
        publish(dir.path(), &[(t, t + 1800, "movie/1356670"), (t + 3600, t + 5400, "movie/71")]).await;
    let router = router(app, &target, Some("+1:00"), Some("-2:00"));
    let rows = table(&router, &vid).await.epg_listings;
    let film = &rows[0];
    assert_eq!(film.has_archive, Some(1));
    assert_eq!(film.start_timestamp, t.to_string());
    assert_eq!(film.stop_timestamp, (t + 1800).to_string());
    let local = chrono::DateTime::from_timestamp(t + 3600, 0).unwrap();
    assert_eq!(film.start, local.format("%Y-%m-%d %H:%M:%S").to_string());
    let (status, xml) = get(&router, "/xmltv.php?username=alice&password=pass").await;
    assert_eq!(status, StatusCode::OK);
    assert!(xml.contains(&format!("catchup-id=\"{t}\"")));
    for key in [&film.start_timestamp, &film.start, &local.format("%Y-%m-%d:%H-%M").to_string()] {
        assert_replay(&router, &vid, key, Some("feature")).await;
    }
}

#[tokio::test]
async fn vod_catchup_minute_start_does_not_play_previous_movie() {
    let dir = tempfile::tempdir().unwrap();
    let t = chrono::Utc::now().timestamp() / 60 * 60 - 7200 + 30;
    let (app, target, vid) = publish(dir.path(), &[(t - 1800, t, "movie/71"), (t, t + 1800, "movie/1356670")]).await;
    let router = router(app, &target, None, None);
    let film = &table(&router, &vid).await.epg_listings[1];
    assert_replay(&router, &vid, &(t - 1).to_string(), Some("preview")).await;
    assert_replay(&router, &vid, &film.start_timestamp, Some("feature")).await;
    let minute = chrono::DateTime::from_timestamp(t, 0).unwrap().format("%Y-%m-%d:%H-%M").to_string();
    assert_replay(&router, &vid, &minute, Some("feature")).await;
    assert_replay(&router, &vid, &film.start, Some("feature")).await;
}

#[tokio::test]
async fn vod_catchup_duplicate_starts_mark_only_resolvable_movies() {
    let dir = tempfile::tempdir().unwrap();
    let t = chrono::Utc::now().timestamp() / 60 * 60 - 7200;
    let (app, target, vid) = publish(
        dir.path(),
        &[
            (t, t + 120, "movie/1356670"),
            (t, t + 300, "movie/42"),
            (t + 600, t + 720, "movie/71"),
            (t + 600, t + 900, "movie/1356670"),
            (t + 1205, t + 1220, "movie/71"),
            (t + 1220, t + 1270, "movie/1356670"),
        ],
    )
    .await;
    let router = router(app, &target, None, None);
    let rows = table(&router, &vid).await.epg_listings;
    assert_eq!(rows.iter().map(|r| r.has_archive.unwrap()).collect::<Vec<_>>(), [1, 0, 0, 0, 1, 1]);
    let (_, xml) = get(&router, "/xmltv.php?username=alice&password=pass").await;
    assert_eq!(xml.matches(&format!("catchup-id=\"{t}\"")).count(), 1);
    assert!(!xml.contains(&format!("catchup-id=\"{}\"", t + 600)));
    assert_replay(&router, &vid, &t.to_string(), Some("feature")).await;
    assert_replay(&router, &vid, &(t + 119).to_string(), Some("feature")).await;
    assert_replay(&router, &vid, &(t + 120).to_string(), None).await;
    assert_replay(&router, &vid, &(t + 600).to_string(), None).await;
    assert_replay(&router, &vid, &(t + 720).to_string(), None).await;
    let minute = chrono::DateTime::from_timestamp(t + 1200, 0).unwrap().format("%Y-%m-%d:%H-%M").to_string();
    assert_replay(&router, &vid, &minute, None).await;
    assert_replay(&router, &vid, &(t + 1220).to_string(), Some("feature")).await;
}

fn bouquet(root: &std::path::Path, cluster: &str, name: &str) {
    let dir = root.join("users/alice");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("xtream_{cluster}_bouquet.json")),
        serde_json::json!([{"id":1,"name":name}]).to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn vod_catchup_exact_interval_conflict_is_resolved_after_movie_visibility() {
    let dir = tempfile::tempdir().unwrap();
    let t = chrono::Utc::now().timestamp() - 7200;
    let (app, target, vid) = publish(
        dir.path(),
        &[(t, t + 120, "movie/71"), (t, t + 120, "movie/1356670"), (t + 300, t + 420, "movie/1356670")],
    )
    .await;
    let router = router(app, &target, None, None);
    for (group, flags, bytes) in [(None, [0, 0], None), (Some("Movies"), [0, 1], Some("feature"))] {
        if let Some(name) = group {
            bouquet(dir.path(), "vod", name);
        }
        let rows = table(&router, &vid).await.epg_listings;
        assert_eq!(rows.len(), 3);
        assert_eq!([rows[0].has_archive.unwrap(), rows[1].has_archive.unwrap()], flags);
        let (_, xml) = get(&router, "/xmltv.php?username=alice&password=pass").await;
        assert_eq!(xml.matches(&format!("catchup-id=\"{t}\"")).count(), usize::from(bytes.is_some()));
        assert_replay(&router, &vid, &t.to_string(), bytes).await;
    }
}

#[tokio::test]
async fn vod_catchup_live_bouquet_controls_xmltv_table_and_both_replay_routes() {
    let dir = tempfile::tempdir().unwrap();
    let now = chrono::Utc::now().timestamp();
    let t = now - 7200;
    let (app, target, vid) =
        publish(dir.path(), &[(t, t + 1800, "movie/1356670"), (now - 60, now + 1800, "movie/71")]).await;
    let router = router(app, &target, None, None);
    for (name, visible) in [("Sports", true), ("News", false)] {
        bouquet(dir.path(), "live", name);
        let (_, listing) = get(&router, "/player_api.php?username=alice&password=pass&action=get_live_streams").await;
        let channels: Vec<serde_json::Value> = serde_json::from_str(&listing).unwrap();
        assert_eq!(channels.len(), usize::from(visible));
        if visible {
            assert_eq!(channels[0]["tv_archive_duration"], 7);
        }
        let (status, body) = get(
            &router,
            &format!(
                "/player_api.php?username=alice&password=pass&action=get_simple_data_table&stream_id={vid}&limit=1"
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let table: ShortEpgResultDto = serde_json::from_str(&body).unwrap();
        let row = &table.epg_listings[0];
        assert_eq!(row.has_archive, Some(u8::from(visible)));
        assert_eq!(
            row.now_playing,
            Some(u8::from(!visible)),
            "no playable archive must start at the current programme"
        );
        let (status, xml) = get(&router, "/xmltv.php?username=alice&password=pass").await;
        assert_eq!(status, StatusCode::OK);
        assert!(xml.contains("<programme "));
        assert_eq!(xml.contains(&format!("catchup-id=\"{t}\"")), visible);
        assert_replay(&router, &vid, &t.to_string(), visible.then_some("feature")).await;

        // The channel's visibility is checked before parsing a nonempty replay key.
        let expected = if visible { StatusCode::BAD_REQUEST } else { StatusCode::NOT_FOUND };
        for uri in replay_routes(&vid, "invalid-start") {
            assert_eq!(response(&router, &uri).await.status(), expected, "{uri}");
        }
    }
}

#[tokio::test]
async fn vod_catchup_retained_movies_need_a_current_vod_input() {
    use crate::model::{ConfigInputFlags, ConfigInputOptions};
    #[derive(Debug)]
    enum MovieInput {
        Active,
        AllSkipVod,
        SkipVod,
        Removed,
        Detached,
        Disabled,
    }
    use MovieInput::{Active, AllSkipVod, Detached, Disabled, Removed, SkipVod};

    let now = chrono::Utc::now().timestamp();
    let t = now - 7200;
    let airings = [(t, t + 1800, "movie/1356670"), (now - 60, now + 1800, "tv/1")];
    for memory in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (app, target, vid) =
            publish_with(dir.path(), &airings, |target, _, _, _| target.use_memory_cache = memory).await;
        let original = app.app_config.sources.load_full();
        let router = router(app.clone(), &target, None, None);
        let movies = streams(&router, "vod").await;
        let movie_id = movies.iter().find(|m| m["tmdb"] == "1356670").unwrap()["stream_id"].as_u64().unwrap();
        // Keep the published Video tree, as in an ordinary live-only refresh. Restoring the
        // config at the end must restore the same movie without republishing the playlist.
        for state in [Active, AllSkipVod, SkipVod, Removed, Detached, Disabled, Active] {
            let mut sources = (*original).clone();
            for input in &mut sources.inputs {
                let is_movie = input.name.as_ref() == "strong";
                match state {
                    AllSkipVod | SkipVod if is_movie || matches!(state, AllSkipVod) => {
                        Arc::make_mut(input).options = Some(ConfigInputOptions {
                            flags: ConfigInputFlags::SkipVod.into(),
                            ..ConfigInputOptions::defaults().clone()
                        });
                    }
                    Disabled if is_movie => Arc::make_mut(input).enabled = false,
                    _ => {}
                }
            }
            if matches!(state, Removed | Detached) {
                sources.sources[0].inputs.retain(|name| name.as_ref() != "strong");
            }
            if matches!(state, Removed) {
                sources.inputs.retain(|input| input.name.as_ref() != "strong");
            }
            app.app_config.sources.store(Arc::new(sources));
            let available = matches!(state, Active);
            assert_eq!(!streams(&router, "vod").await.is_empty(), available, "{state:?}, memory={memory}");
            let (_, info) = get(
                &router,
                &format!("/player_api.php?username=alice&password=pass&action=get_vod_info&vod_id={movie_id}"),
            )
            .await;
            let info: serde_json::Value = serde_json::from_str(&info).unwrap();
            assert_eq!(info["movie_data"]["stream_id"].as_u64(), available.then_some(movie_id));
            let (status, _) = get(&router, &format!("/movie/alice/pass/{movie_id}")).await;
            assert_eq!(status, if available { StatusCode::PARTIAL_CONTENT } else { StatusCode::NOT_FOUND });
            assert_eq!(streams(&router, "live").await[0]["tv_archive_duration"], if available { 7 } else { 0 });
            let rows = table(&router, &vid).await.epg_listings;
            assert_eq!(rows[0].has_archive, Some(u8::from(available)));
            assert_eq!(rows[0].now_playing, Some(u8::from(!available)));
            let (_, xml) = get(&router, "/xmltv.php?username=alice&password=pass").await;
            assert_eq!(xml.contains(&format!("catchup-id=\"{t}\"")), available);
            assert_replay(&router, &vid, &t.to_string(), available.then_some("feature")).await;
        }
    }
}

#[tokio::test]
async fn vod_catchup_member_and_alias_replay_the_published_group_epg() {
    use crate::repository::{get_target_storage_path, FailoverGroupRecord, FailoverGroupStore, GroupMember};
    use shared::model::{FailoverGroupOrigin, FailoverGroupPolicy, FailoverGroupsTargetConfig, VirtualId};
    let dir = tempfile::tempdir().unwrap();
    let t = chrono::Utc::now().timestamp() - 7200;
    let (app, target, vid) = publish_with(dir.path(), &[(t, t + 1800, "movie/1356670")], |target, _, _, _| {
        target.options.as_mut().unwrap().failover_groups =
            Some(FailoverGroupsTargetConfig { enabled: true, ..Default::default() });
        target.favourites = Some(vec![crate::model::ConfigFavourites {
            cluster: shared::model::XtreamCluster::Live,
            group: "Favourites".into(),
            filter: shared::foundation::get_filter(r#"Group = "Sports""#, None).unwrap(),
            match_as_ascii: false,
        }]);
    })
    .await;
    let group_vid = VirtualId::new(vid.parse().unwrap());
    let member_vid = VirtualId::new(9001);
    let alias_vid = VirtualId::new(9002);
    let live = super::short_epg_live_item();
    let group = FailoverGroupRecord {
        group_vid,
        key: "simulcast".into(),
        origin: FailoverGroupOrigin::Auto,
        policy: FailoverGroupPolicy::Auto,
        orphaned: vec![],
        members: vec![GroupMember {
            member_vid,
            input_name: live.input_name,
            provider_id: 10,
            input_stream_id: "10".into(),
            url: live.url,
            item_type: live.item_type,
            cluster: live.xtream_cluster,
            title: live.title,
            archive: None,
            epg_channel_id: Some("member.other-guide".into()),
            additional_properties: live.additional_properties,
            input_url: live.input_url,
            upstream_user_agent: None,
        }],
    };
    let path = get_target_storage_path(&app.app_config.config.load(), &target.name).unwrap();
    let router = router(app.clone(), &target, None, None);
    bouquet(dir.path(), "live", "Favourites");
    let listed = streams(&router, "live").await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["tv_archive_duration"], 7);
    let favourite = VirtualId::new(serde_json::from_value(listed[0]["stream_id"].clone()).unwrap());
    assert_ne!(favourite, group_vid);
    FailoverGroupStore::write(&path, &[group], &[(alias_vid, group_vid), (favourite, group_vid)], None).unwrap();
    app.playlists.bump_failover_group_generation(&target.name);
    assert_eq!(table(&router, &favourite.to_string()).await.epg_listings[0].has_archive, Some(1));
    assert_replay(&router, &favourite.to_string(), &t.to_string(), Some("feature")).await;
    assert_replay(&router, &group_vid.to_string(), &t.to_string(), None).await;
    bouquet(dir.path(), "live", "Sports");
    assert_replay(&router, &favourite.to_string(), &t.to_string(), None).await;
    for id in [group_vid, member_vid, alias_vid] {
        assert_replay(&router, &id.to_string(), &t.to_string(), Some("feature")).await;
    }
    bouquet(dir.path(), "live", "News");
    assert_replay(&router, &member_vid.to_string(), &t.to_string(), None).await;
}

#[tokio::test]
async fn vod_catchup_and_ordinary_movies_preserve_the_upstream_suffix() {
    use shared::model::{InputType, PlaylistItemType, StreamProperties};
    let client = loopback_client();
    let t = chrono::Utc::now().timestamp() - 7200;
    for (stored, upstream_suffix, advertised, client_suffixes) in
        [("", "", "mp4", &[""][..]), ("MKV", ".MKV", "mkv", &[".MKV", ".mkv", ""][..])]
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let path = format!("/movie/u/p/1356670{upstream_suffix}");
        let origin = Router::new().route(&path, axum::routing::get(|| async { "movie bytes" }));
        let server = tokio::spawn(async move { axum::serve(listener, origin).await.unwrap() });
        for replay_enabled in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (app, target, vid) =
                publish_with(dir.path(), &[(t, t + 1800, "movie/1356670")], |target, [_, movie, _], inputs, _| {
                    let input = &mut inputs[1];
                    if !replay_enabled {
                        target.options.as_mut().unwrap().epg_output.vod_catchup.clear();
                    }
                    movie.item_type = PlaylistItemType::Video;
                    movie.url = format!("{base}{path}").into();
                    if let Some(StreamProperties::Video(video)) = &mut movie.additional_properties {
                        video.container_extension = stored.into();
                    }
                    input.input_type = InputType::Xtream;
                    input.url.clone_from(&base);
                    input.username = Some("u".into());
                    input.password = Some("p".into());
                })
                .await;
            let router = router(app, &target, None, None);
            let movies = streams(&router, "vod").await;
            let movie = movies.iter().find(|m| m["tmdb"] == "1356670").unwrap();
            assert_eq!(movie["container_extension"], advertised);
            let mut uris: Vec<_> =
                client_suffixes.iter().map(|ext| format!("/movie/alice/pass/{}{ext}", movie["stream_id"])).collect();
            if replay_enabled {
                uris.extend(replay_routes(&vid, &t.to_string()));
            }
            for uri in uris {
                let res = response(&router, &uri).await;
                assert!(res.status().is_redirection(), "{uri}: {}", res.status());
                let location = res.headers()[header::LOCATION].to_str().unwrap();
                assert_eq!(location, format!("{base}{path}"));
                let upstream = client.get(location).send().await.unwrap();
                assert_eq!(upstream.status(), StatusCode::OK);
                assert_eq!(upstream.text().await.unwrap(), "movie bytes");
            }
        }
        server.abort();
    }
}

#[tokio::test]
async fn vod_catchup_missing_guide_does_not_fall_back_to_provider() {
    use super::super::{m3u_timeshift_input, m3u_timeshift_item};
    use crate::repository::{xtream_get_epg_file_path_for_target, xtream_get_storage_path};

    let dir = tempfile::tempdir().unwrap();
    let t = chrono::Utc::now().timestamp() - 7200;
    let (app, target, vid) =
        publish_with(dir.path(), &[(t, t + 1800, "movie/1356670")], |_, [live, _, _], inputs, _| {
            let provider = m3u_timeshift_item();
            let input = m3u_timeshift_input();
            live.input_name = input.name.clone();
            live.url = provider.url;
            live.additional_properties = provider.additional_properties;
            inputs[0] = crate::model::ConfigInput { id: 1, enabled: true, ..input };
        })
        .await;
    let storage = xtream_get_storage_path(&app.app_config.config.load(), &target.name).unwrap();
    let router = router(app.clone(), &target, None, None);
    let start = t.to_string();
    assert_replay(&router, &vid, &start, Some("feature")).await;
    std::fs::remove_file(xtream_get_epg_file_path_for_target(&storage)).unwrap();
    assert_replay(&router, &vid, &start, None).await;

    // The provider archive is still usable if this channel no longer opts into VOD replay.
    let mut sources = (*app.app_config.sources.load_full()).clone();
    let target = Arc::make_mut(&mut sources.sources[0].targets[0]);
    target.options.as_mut().unwrap().epg_output.vod_catchup.clear();
    app.app_config.sources.store(Arc::new(sources));
    for uri in replay_routes(&vid, &start) {
        let res = response(&router, &uri).await;
        assert!(res.status().is_redirection(), "{uri}: {}", res.status());
        assert_eq!(res.headers()[header::LOCATION], format!("http://provider.example/channel/video-{t}-1800.m3u8"));
    }
}

#[tokio::test]
async fn vod_catchup_guide_queries_do_not_fall_back_to_provider_without_local_guide() {
    use crate::repository::{xtream_get_epg_file_path_for_target, xtream_get_storage_path};
    use shared::model::InputType;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let hits = Arc::new(AtomicUsize::new(0));
    let origin_hits = Arc::clone(&hits);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let origin = Router::new().route(
        "/player_api.php",
        axum::routing::get(move || {
            origin_hits.fetch_add(1, Ordering::SeqCst);
            async { axum::Json(serde_json::json!({"epg_listings": [{"title": "from provider"}]})) }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, origin).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let t = chrono::Utc::now().timestamp() - 7200;
    let (app, target, vid) =
        publish_with(dir.path(), &[(t, t + 1800, "movie/1356670")], |_, [live, _, _], inputs, _| {
            live.provider_id = 101;
            live.input_stream_id = "101".into();
            live.url = format!("{base}/live/u/p/101.ts").into();
            let input = &mut inputs[0];
            input.input_type = InputType::Xtream;
            input.url.clone_from(&base);
            input.username = Some("u".into());
            input.password = Some("p".into());
        })
        .await;
    let storage = xtream_get_storage_path(&app.app_config.config.load(), &target.name).unwrap();
    std::fs::remove_file(xtream_get_epg_file_path_for_target(&storage)).unwrap();
    app.http_clients.default.store(Arc::new(loopback_client()));
    let router = router(app.clone(), &target, None, None);
    let guide_url = |action| format!("/player_api.php?username=alice&password=pass&action={action}&stream_id={vid}");
    for action in ["get_short_epg", "get_simple_data_table"] {
        let (status, body) = get(&router, &guide_url(action)).await;
        assert_eq!(status, StatusCode::OK, "{action}");
        assert!(serde_json::from_str::<ShortEpgResultDto>(&body).unwrap().epg_listings.is_empty(), "{action}");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // Removing only the opt-in restores the short EPG redirect and the upstream table.
    let mut sources = (*app.app_config.sources.load_full()).clone();
    let target = Arc::make_mut(&mut sources.sources[0].targets[0]);
    target.options.as_mut().unwrap().epg_output.vod_catchup.clear();
    app.app_config.sources.store(Arc::new(sources));

    let short = response(&router, &guide_url("get_short_epg")).await;
    assert_eq!(short.status(), StatusCode::FOUND);
    assert_eq!(
        short.headers()[header::LOCATION],
        format!("{base}/player_api.php?username=u&password=p&action=get_short_epg&stream_id=101")
    );
    let (status, body) = get(&router, &guide_url("get_simple_data_table")).await;
    assert_eq!(status, StatusCode::OK);
    let table: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(table["epg_listings"][0]["title"], "from provider");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn vod_catchup_does_not_change_provider_request_clock() {
    use super::super::{cache_xtream_test_item, m3u_timeshift_input, m3u_timeshift_item, short_epg_target};
    let dir = tempfile::tempdir().unwrap();
    let app = super::create_test_app_state(crate::model::Config {
        storage_dir: dir.path().to_string_lossy().into_owned(),
        ..Default::default()
    });
    let mut target = short_epg_target();
    target
        .options
        .get_or_insert_with(Default::default)
        .epg_output
        .vod_catchup
        .insert("another.channel".into(), 7u16.try_into().unwrap());
    let target = Arc::new(target);
    let mut item = m3u_timeshift_item();
    item.provider_id = 100;
    cache_xtream_test_item(&app, &target, item, Some(m3u_timeshift_input())).await;
    let router = router(app, &target, Some("-2:00"), Some("+1:00"));
    for uri in replay_routes("100", "1704067200") {
        let res = response(&router, &uri).await;
        assert!(res.status().is_redirection(), "{} for {uri}", res.status());
        assert_eq!(res.headers()[header::LOCATION], "http://provider.example/channel/video-1704070800-1800.m3u8");
    }
}
