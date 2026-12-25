use super::{
    create_test_vod_item, response_body_text, short_epg_live_item, short_epg_target, xtream_get_catchup_response,
    xtream_player_api_stream,
};
use crate::{
    api::{
        endpoints::xtream_api::{ApiStreamContext, ApiStreamRequest},
        model::{create_test_app_state, AppState, UserApiRequest},
    },
    auth::Fingerprint,
    model::{
        Config, ConfigInput, ConfigSource, ConfigTarget, Epg, LibraryConfig, LibraryScanDirectory,
        ProxyUserCredentials, SourcesConfig,
    },
    repository::{persist_playlist, TargetPlaylistPersistOptions, XtreamPlaylistJsonIterator},
};
use axum::{
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
};
use futures::StreamExt;
use shared::{
    model::{
        ClusterFlags, EpgChannel, EpgEpisodeNum, EpgProgramme, InputType, LibraryConfigDto, PlaylistGroup,
        PlaylistItem, PlaylistItemType, StreamProperties, XtreamCluster, XtreamPlaylistItem,
    },
    utils::Internable,
};
use std::sync::Arc;

mod routes;

async fn publish(root: &std::path::Path, airings: &[(i64, i64, &str)]) -> (Arc<AppState>, Arc<ConfigTarget>, String) {
    publish_with(root, airings, |_, _, _, _| {}).await
}

async fn publish_with(
    root: &std::path::Path,
    airings: &[(i64, i64, &str)],
    configure: impl FnOnce(&mut ConfigTarget, &mut [XtreamPlaylistItem; 3], &mut Vec<ConfigInput>, &mut EpgChannel),
) -> (Arc<AppState>, Arc<ConfigTarget>, String) {
    let mut library = LibraryConfig::from(&LibraryConfigDto::default());
    library.scan_directories.push(LibraryScanDirectory {
        enabled: true,
        path: root.to_string_lossy().into_owned(),
        ..Default::default()
    });
    let app = create_test_app_state(Config {
        storage_dir: root.to_string_lossy().into_owned(),
        user_config_dir: Some(root.join("users").to_string_lossy().into_owned()),
        library: Some(library),
        ..Default::default()
    });
    let mut target = short_epg_target();
    target
        .options
        .get_or_insert_with(Default::default)
        .epg_output
        .vod_catchup
        .insert("f1.calendar".into(), std::num::NonZeroU16::new(7).unwrap());
    let live = short_epg_live_item();
    let channel_id = live.epg_channel_id.clone().unwrap();
    let [movie, other] = [(1_356_670, "feature"), (71, "preview")].map(|(tmdb, name)| {
        let file = root.join(format!("{name}.mp4"));
        std::fs::write(&file, format!("the {name}")).unwrap();
        let mut movie =
            create_test_vod_item(&format!("file://{}", file.display()), "mp4", PlaylistItemType::LocalVideo);
        movie.group = if name == "feature" { "Movies" } else { "Previews" }.intern();
        movie.provider_id = tmdb;
        movie.input_stream_id = tmdb.to_string().intern();
        if let Some(StreamProperties::Video(v)) = &mut movie.additional_properties {
            v.tmdb = Some(tmdb);
        }
        movie
    });
    let mut inputs = vec![
        ConfigInput { name: live.input_name.clone(), input_type: InputType::M3u, enabled: true, ..Default::default() },
        ConfigInput {
            name: movie.input_name.clone(),
            input_type: InputType::Library,
            enabled: true,
            ..Default::default()
        },
    ];
    let mut items = [live, movie, other];
    let mut ch = EpgChannel::new(channel_id.clone());
    for &(start, stop, reference) in airings {
        let mut p = EpgProgramme::new(start, stop, channel_id.clone());
        if !reference.is_empty() {
            p.episode_nums.push(EpgEpisodeNum { system: Some("themoviedb.org".intern()), value: reference.intern() });
        }
        p.catchup_id = Some("upstream-id-is-not-authority".intern());
        ch.programmes.push(p);
    }
    configure(&mut target, &mut items, &mut inputs, &mut ch);
    let target = Arc::new(target);
    let vid = publish_lineup(&app, &target, inputs, &items, vec![Arc::new(ch)]).await;
    (app, target, vid)
}

fn playlist_groups(items: &[XtreamPlaylistItem]) -> Vec<PlaylistGroup> {
    items
        .iter()
        .map(|item| PlaylistGroup {
            id: 1,
            title: item.group.clone(),
            xtream_cluster: item.xtream_cluster,
            channels: vec![PlaylistItem::from(item)],
        })
        .collect()
}

async fn publish_lineup(
    app: &AppState,
    target: &Arc<ConfigTarget>,
    inputs: Vec<ConfigInput>,
    items: &[XtreamPlaylistItem],
    channels: Vec<Arc<EpgChannel>>,
) -> String {
    app.app_config.sources.store(Arc::new(SourcesConfig {
        sources: vec![ConfigSource {
            inputs: inputs.iter().map(|input| input.name.clone()).collect(),
            targets: vec![target.clone()],
        }],
        inputs: inputs.into_iter().map(Arc::new).collect(),
        ..Default::default()
    }));
    let mut groups = playlist_groups(items);
    crate::processing::processor::process_favourites(&mut groups, target.favourites.as_deref());
    let movie_channels = target.movie_guide_channels();
    let keep_output_rows = |id: &str| movie_channels.as_ref().is_some_and(|c| c.archive_for_guide_id(id).is_some());
    let guide = crate::processing::parser::xmltv::flatten_tvguide(
        vec![Epg { children: channels, ..Default::default() }],
        Some(&keep_output_rows),
    )
    .unwrap();
    persist_playlist(
        &app.app_config,
        &mut groups,
        Some(&guide),
        target,
        Some(&app.playlists),
        TargetPlaylistPersistOptions::default(),
    )
    .await
    .unwrap();
    groups[0].channels[0].header.virtual_id.to_string()
}

#[tokio::test]
async fn vod_catchup_published_guide_and_timeshift_agree() {
    let dir = tempfile::tempdir().unwrap();
    let now = chrono::Utc::now().timestamp();
    let (app, target, vid) = publish(
        dir.path(),
        &[
            (now - 900_000, now - 899_000, "movie/1356670"),
            (now - 7200, now - 3600, "movie/1356670"),
            (now - 3600, now - 1800, "movie/42"),
            (now - 1800, now + 1800, "tv/1356670"),
            (now + 1800, now + 5400, "movie/1356670"),
        ],
    )
    .await;
    let fp = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:12345".parse().unwrap());
    let mut headers = HeaderMap::new();
    headers.insert(header::RANGE, "bytes=4-10".parse().unwrap());
    for (clusters, filter, visible) in [
        (ClusterFlags::all(), None, true),
        (ClusterFlags::Live, None, false),
        (ClusterFlags::all(), Some(r#"Group != "Movies""#), false),
    ] {
        let mut user = ProxyUserCredentials::default();
        user.t_is_api_user = true; // No external server URL is needed for resource rewriting in this fixture.
        user.output_clusters = clusters;
        user.t_filter = filter.map(|expr| Arc::new(shared::foundation::get_filter(expr, None).unwrap()));
        let user = Arc::new(user);
        let mut listing =
            XtreamPlaylistJsonIterator::new(XtreamCluster::Live, &app.app_config, &app.playlists, &target, None, &user)
                .await
                .unwrap();
        let (json, _) = listing.next().await.unwrap().unwrap();
        let item: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(item["tv_archive"], u8::from(visible));
        assert_eq!(item["tv_archive_duration"], if visible { 7 } else { 0 });
        drop(listing);
        let table = xtream_get_catchup_response(&app, &user, &target, &vid, "", "", 0).await.into_response();
        let table: serde_json::Value = serde_json::from_str(&response_body_text(table).await.unwrap()).unwrap();
        let flags: Vec<_> =
            table["epg_listings"].as_array().unwrap().iter().map(|e| e["has_archive"].as_u64().unwrap()).collect();
        if visible {
            assert_eq!(flags, [1, 0, 0, 0]);
        } else {
            assert_eq!(flags, [0, 0]);
            assert_eq!(table["epg_listings"][0]["now_playing"], 1);
        }
        for (start, playable) in [(-900_000, false), (-7200, visible), (-3600, false), (-1800, false), (1800, false)] {
            let response = xtream_player_api_stream(
                &fp,
                &headers,
                &app,
                &UserApiRequest::default(),
                ApiStreamRequest::from(
                    ApiStreamContext::Timeshift,
                    "",
                    "",
                    &format!("{vid}.ts"),
                    &format!("60/{}", now + start),
                ),
                Some((user.clone(), target.clone())),
                false,
            )
            .await
            .into_response();
            let (stream_id, path) = (format!("{vid}.ts"), format!("60/{}", now + start));
            let mut own = ApiStreamRequest::from(ApiStreamContext::Timeshift, "", "", &stream_id, &path);
            own.own_archive = Some(&path);
            let owner = Some((user.clone(), target.clone()));
            let own = xtream_player_api_stream(&fp, &headers, &app, &UserApiRequest::default(), own, owner, false)
                .await
                .into_response();
            if playable {
                assert_ne!(response_body_text(own).await.as_deref(), Ok("feature"), "the movie does not take over");
                assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
                assert_eq!(response_body_text(response).await.unwrap(), "feature");
            } else {
                assert_eq!(own.status(), StatusCode::NOT_FOUND, "what the replay refuses stays refused");
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
            }
        }
    }
}

#[tokio::test]
async fn own_archive_utc_start_reads_the_repeated_guide_hour() {
    let dir = tempfile::tempdir().unwrap();
    let now = chrono::Utc::now().timestamp();
    let (app, target, vid) = publish(dir.path(), &[(now - 7200, now - 3600, "movie/1356670")]).await;
    let fp = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:12345".parse().unwrap());
    let mut user = ProxyUserCredentials::default();
    user.t_is_api_user = true;
    user.output_clusters = ClusterFlags::all();
    user.epg_timeshift = Some("Europe/Madrid".into());
    let user = Arc::new(user);
    let action_path = "60/2024-10-27:02-30";
    let stream_id = format!("{vid}.ts");
    let mut own = ApiStreamRequest::from(ApiStreamContext::Timeshift, "", "", &stream_id, action_path);
    own.own_archive = Some("60/2024-10-27:01-30");
    let response = xtream_player_api_stream(
        &fp,
        &HeaderMap::new(),
        &app,
        &UserApiRequest::default(),
        own,
        Some((user.clone(), target.clone())),
        false,
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::NOT_FOUND, "the UTC start is known, the old programme is gone");
    let provider = ApiStreamRequest::from(ApiStreamContext::Timeshift, "", "", &stream_id, action_path);
    let response = xtream_player_api_stream(
        &fp,
        &HeaderMap::new(),
        &app,
        &UserApiRequest::default(),
        provider,
        Some((user, target)),
        false,
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "without an own archive the repeated hour stays unreadable");
}
