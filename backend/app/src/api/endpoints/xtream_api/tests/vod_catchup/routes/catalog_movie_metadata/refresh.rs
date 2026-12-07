use super::super::{loopback_client, Fixture};
use crate::{
    api::{endpoints::xtream_api::tests::short_epg_target, model::create_test_app_state},
    model::{Config, ConfigInput, ConfigInputOptions, ConfigSource, EpgConfig, EpgSource, SourcesConfig},
    processing::processor::{exec_processing, ProcessingRun},
    repository::{epg_query_channel_by_storage_key, iter_raw_xtream_target_playlist},
};
use axum::{
    extract::Query,
    http::{header, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json, Router,
};
use futures::TryStreamExt;
use serde_json::json;
use shared::model::{
    ConfigInputOptionsDto, EpgSourceDto, InputType, NoopSink, StreamProperties, VodMovieIds, XtreamCluster,
};
use std::{
    collections::HashMap,
    sync::{mpsc, Arc},
};
use tokio::{net::TcpListener, task::JoinHandle};

const CHANNEL: &str = "cinema";
const MOVIE: u32 = 42;
const EDITION: &str = "Catalogue edition";

fn source_guide() -> String {
    let tomorrow = chrono::Utc::now() + chrono::Duration::days(1);
    let stamp = |hour| (tomorrow + chrono::Duration::hours(hour)).format("%Y%m%d%H%M%S +0000");
    let airing = |hour| {
        format!(
            r#"<programme channel="{CHANNEL}" start="{}" stop="{}"><title>Schedule title</title><desc>Broadcast synopsis</desc><episode-num system="themoviedb.org">movie/{MOVIE}</episode-num></programme>"#,
            stamp(hour),
            stamp(hour + 1)
        )
    };
    format!(
        r#"<tv><channel id="{CHANNEL}"><display-name>Cinema</display-name></channel>{}{}</tv>"#,
        airing(0),
        airing(2)
    )
}

fn player_response(action: &str) -> Response {
    let body = match action {
        "login" => json!({"user_info": {"status": "Active"}}),
        "get_live_categories" => json!([{"category_id": 1, "category_name": "Live"}]),
        "get_live_streams" => json!([{"category_id": 1, "stream_id": 10, "name": "Cinema", "epg_channel_id": CHANNEL}]),
        "get_vod_categories" => json!([{"category_id": 2, "category_name": "Movies"}]),
        "get_vod_streams" => json!([{
            "category_id": 2, "stream_id": 20, "name": EDITION, "tmdb": MOVIE, "container_extension": "mp4",
            "rating": "7.25", "year": "2019"
        }]),
        "get_vod_info" => json!({
            "movie_data": {"category_id": 2, "stream_id": 20, "name": EDITION, "container_extension": "mp4"},
            "info": {
                "name": EDITION, "tmdb_id": MOVIE.to_string(), "plot": "Only the provider knows this synopsis.",
                "mpaa_rating": "PG-13"
            }
        }),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    Json(body).into_response()
}

struct Provider {
    url: String,
    requests: mpsc::Receiver<String>,
    task: JoinHandle<()>,
}

impl Provider {
    async fn start(guide: String) -> Self {
        let (log, requests) = mpsc::channel();
        let router = Router::new().fallback(move |uri: Uri, Query(query): Query<HashMap<String, String>>| {
            let action = match uri.path() {
                "/player_api.php" => query.get("action").map_or("login", String::as_str),
                path => path,
            };
            log.send(action.to_owned()).unwrap();
            let response = if action == "/xmltv.php" {
                ([(header::CONTENT_TYPE, "application/xml")], guide.clone()).into_response()
            } else {
                player_response(action)
            };
            std::future::ready(response)
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { url, requests, task }
    }

    fn take_requests(&self) -> Vec<String> {
        let mut actions: Vec<_> = self.requests.try_iter().collect();
        actions.sort_unstable();
        actions
    }
}

impl Drop for Provider {
    fn drop(&mut self) { self.task.abort(); }
}

async fn cold_refresh(url: &str, metadata_enabled: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let app = create_test_app_state(Config {
        storage_dir: dir.path().to_str().unwrap().into(),
        user_config_dir: Some(dir.path().join("users").to_str().unwrap().into()),
        ..Default::default()
    });
    let input = Arc::new(ConfigInput {
        id: 1,
        name: "origin".into(),
        input_type: InputType::Xtream,
        enabled: true,
        url: url.into(),
        username: Some("fixture".into()),
        password: Some("pass".into()),
        epg: Some(EpgConfig {
            sources: vec![EpgSource::from(&EpgSourceDto { url: format!("{url}/xmltv.php"), ..Default::default() })],
            smart_match: None,
            configured_sources: None,
        }),
        // If a regression enables VOD resolution, observe its request before the refresh returns.
        options: Some(ConfigInputOptions::from(&ConfigInputOptionsDto {
            skip_series: true,
            resolve_background: false,
            ..Default::default()
        })),
        ..Default::default()
    });
    let mut target = short_epg_target();
    if metadata_enabled {
        target.options.get_or_insert_with(Default::default).epg_output.catalog_movie_metadata.insert(CHANNEL.into());
    }
    let target = Arc::new(target);
    let sources = SourcesConfig {
        sources: vec![ConfigSource { inputs: vec![input.name.clone()], targets: vec![target.clone()] }],
        inputs: vec![input],
        ..Default::default()
    };
    let selected = sources.validate_targets(None).unwrap();
    app.app_config.sources.store(Arc::new(sources));
    app.active_provider.update_config(&app.app_config);
    exec_processing(
        ProcessingRun::new(loopback_client(), app.app_config.clone(), Arc::new(selected), NoopSink)
            .with_playlist_state(app.playlists.clone())
            .with_provider_manager(app.active_provider.clone())
            .with_metadata_manager(app.metadata_manager.clone()),
    )
    .await;
    Fixture::from_parts(dir, app, target, String::new())
}

#[tokio::test]
async fn catalog_movie_metadata_refresh_does_not_fetch_movie_details() {
    // Recent EPG downloads are shared by URL. Use distinct origins so both refreshes start cold.
    let guide = source_guide();
    let baseline_provider = Provider::start(guide.clone()).await;
    let opted_in_provider = Provider::start(guide).await;
    let off = cold_refresh(&baseline_provider.url, false).await;
    let on = cold_refresh(&opted_in_provider.url, true).await;
    let baseline = baseline_provider.take_requests();
    let opted_in = opted_in_provider.take_requests();
    assert!(baseline.iter().any(|action| action == "/xmltv.php"), "cold EPG acquisition: {baseline:?}");
    assert!(baseline.iter().any(|action| action == "get_vod_streams"), "cold acquisition: {baseline:?}");
    assert!(!baseline.iter().any(|action| action == "get_vod_info"), "unexpected baseline fetch: {baseline:?}");
    assert_eq!(opted_in, baseline, "enabling catalogue metadata must not change provider traffic");

    for (fix, enabled) in [(&off, false), (&on, true)] {
        let app = &fix.app.app_config;
        let movies: Vec<_> = iter_raw_xtream_target_playlist(app, &fix.target, XtreamCluster::Video)
            .await
            .expect("published Video database")
            .try_collect()
            .await
            .unwrap();
        let [movie] = movies.as_slice() else { panic!("expected one published movie; enabled={enabled}") };
        let Some(StreamProperties::Video(video)) = &movie.additional_properties else { panic!("missing Video facts") };
        assert_eq!((movie.name.as_ref(), video.tmdb), (EDITION, Some(MOVIE)));
        assert!(video.details.as_ref().and_then(|details| details.plot.as_ref()).is_none());
        let channel = epg_query_channel_by_storage_key(&app.file_locks, &fix.epg_path(), &CHANNEL.into())
            .await
            .unwrap()
            .expect("published cinema channel");
        assert_eq!(channel.programmes.len(), 2);
        for airing in &channel.programmes {
            assert_eq!(airing.tmdb_movie_id(), Some(MOVIE));
            assert_eq!(
                airing.vod_movie_ids.as_ref().map(VodMovieIds::as_slice),
                enabled.then_some([movie.virtual_id].as_slice())
            );
        }
    }
}

#[tokio::test]
async fn catalog_movie_metadata_xmltv_reads_each_viewers_guide_without_contacting_the_provider() {
    let source = source_guide();
    let schedule: super::Guide = quick_xml::de::from_str(&source).unwrap();
    let provider = Provider::start(source).await;
    let fix = cold_refresh(&provider.url, true).await;
    fix.app.http_clients.default.store(Arc::new(loopback_client()));

    // Both viewers can see Cinema. Only Bob has an empty VOD bouquet.
    let mut proxy = (*fix.app.app_config.api_proxy.load_full().unwrap()).clone();
    let mut bob = (*proxy.user[0].credentials[0]).clone();
    bob.username = "bob".into();
    proxy.user[0].credentials.push(Arc::new(bob));
    fix.app.app_config.set_api_proxy(proxy).unwrap();
    let dir = fix.dir.path().join("users/bob");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("xtream_vod_bouquet.json"), "[]").unwrap();

    let refresh = provider.take_requests();
    assert!(refresh.iter().any(|action| action == "get_vod_streams"), "expected cold VOD acquisition: {refresh:?}");
    assert_eq!(schedule.programme.len(), 2);
    for (viewer, title, synopsis) in
        [("alice", EDITION, None), ("bob", "Schedule title", Some("Broadcast synopsis")), ("alice", EDITION, None)]
    {
        let view = super::guide(&fix, viewer, "xtream").await;
        let requests = provider.take_requests();
        assert!(requests.is_empty(), "{viewer}: XMLTV contacted the provider: {requests:?}");
        assert_eq!(view.programme.len(), schedule.programme.len(), "{viewer}");
        for (row, airing) in view.programme.iter().zip(&schedule.programme) {
            assert_eq!(
                (&row.channel, &row.start, &row.stop),
                (&airing.channel, &airing.start, &airing.stop),
                "{viewer}"
            );
            assert_eq!(row.title, [title], "{viewer} at {}", row.start);
            assert_eq!(row.desc.as_deref(), synopsis, "{viewer} at {}", row.start);
            assert_eq!(row.date.as_deref(), (viewer == "alice").then_some("2019"), "{viewer} at {}", row.start);
            assert_eq!(row.score(), (viewer == "alice").then_some("7.25/10"), "{viewer} at {}", row.start);
            assert_eq!(row.content_rating(), None, "the label only exists in get_vod_info");
            assert_eq!(row.archive, None, "{viewer} at {}", row.start);
        }
    }
}
