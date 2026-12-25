use super::{publish_with, response_body_text, AppState, ConfigTarget};
use crate::{
    api::endpoints::{m3u_api::m3u_api_register, xmltv_api::xmltv_api_register, xtream_api::xtream_api_register},
    model::{ConfigInput, ConfigInputFlags, ConfigInputOptions, SourcesConfig},
    repository::{xtream_get_epg_file_path_for_target, xtream_get_storage_path},
};
use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{header, Request, StatusCode},
    Router,
};
use shared::model::{
    ApiProxyConfigDto, ApiProxyServerInfoDto, EpgChannel, ProxyUserCredentialsDto, ShortEpgResultDto, StreamProperties,
    TargetUserDto, VideoStreamProperties, XtreamPlaylistItem,
};
use std::{collections::BTreeSet, net::SocketAddr, path::PathBuf, sync::Arc};
use tempfile::TempDir;
use tower::ServiceExt;

mod catalog_movie_metadata;
mod failover_fallback;
mod guide_identity;
mod regressions;

#[derive(serde::Deserialize)]
pub(super) struct XmlGuide {
    #[serde(default)]
    channel: Vec<XmlChannel>,
    #[serde(default)]
    programme: Vec<XmlProgramme>,
}
#[derive(serde::Deserialize)]
pub(super) struct XmlChannel {
    #[serde(rename = "@id")]
    id: String,
}
#[derive(serde::Deserialize)]
pub(super) struct XmlProgramme {
    #[serde(default)]
    title: String,
    #[serde(rename = "@channel")]
    channel: String,
    #[serde(rename = "@catchup-id")]
    replay: Option<String>,
}

pub(super) struct Fixture {
    pub(super) dir: TempDir,
    pub(super) app: Arc<AppState>,
    pub(super) target: Arc<ConfigTarget>,
    pub(super) vid: String,
    pub(super) router: Router,
    original_sources: Arc<SourcesConfig>,
}

impl Fixture {
    async fn new(airings: &[(i64, i64, &str)]) -> Self { Self::with_config(airings, |_, _, _, _| {}).await }

    async fn with_config(
        airings: &[(i64, i64, &str)],
        configure: impl FnOnce(&mut ConfigTarget, &mut [XtreamPlaylistItem; 3], &mut Vec<ConfigInput>, &mut EpgChannel),
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (app, target, vid) = publish_with(dir.path(), airings, configure).await;
        Self::from_parts(dir, app, target, vid)
    }

    fn from_parts(dir: TempDir, app: Arc<AppState>, target: Arc<ConfigTarget>, vid: String) -> Self {
        let original_sources = app.app_config.sources.load_full();
        let router = router(&app, &target, None, None, None);
        Self { dir, app, target, vid, router, original_sources }
    }

    fn set_router(&mut self, display: Option<&str>, request: Option<&str>, filter: Option<&str>) {
        self.router = router(&self.app, &self.target, display, request, filter);
    }

    fn reset_sources_with(&self, edit: impl FnOnce(&mut SourcesConfig)) {
        let mut sources = (*self.original_sources).clone();
        edit(&mut sources);
        self.app.app_config.sources.store(Arc::new(sources));
    }

    fn mutate_sources(&self, edit: impl FnOnce(&mut SourcesConfig)) {
        let mut sources = (*self.app.app_config.sources.load_full()).clone();
        edit(&mut sources);
        self.app.app_config.sources.store(Arc::new(sources));
    }

    fn set_vod_catchup(&self, keys: &[&str]) {
        self.mutate_sources(|sources| {
            let channels =
                &mut Arc::make_mut(&mut sources.sources[0].targets[0]).options.as_mut().unwrap().epg_output.vod_catchup;
            channels.clear();
            for key in keys {
                channels.insert((*key).into(), 7u16.try_into().unwrap());
            }
        });
    }

    fn bouquet(&self, cluster: &str, name: &str) {
        let dir = self.dir.path().join("users/alice");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("xtream_{cluster}_bouquet.json")),
            serde_json::json!([{"id":1,"name":name}]).to_string(),
        )
        .unwrap();
    }

    fn epg_path(&self) -> PathBuf {
        let storage = xtream_get_storage_path(&self.app.app_config.config.load(), &self.target.name).unwrap();
        xtream_get_epg_file_path_for_target(&storage)
    }

    async fn send(&self, mut request: Request<Body>) -> axum::response::Response {
        request.extensions_mut().insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
        self.router.clone().oneshot(request).await.unwrap()
    }

    async fn response(&self, uri: &str) -> axum::response::Response {
        self.send(Request::get(uri).header(header::RANGE, "bytes=4-10").body(Body::empty()).unwrap()).await
    }

    async fn get(&self, uri: &str) -> (StatusCode, String) {
        let res = self.response(uri).await;
        (res.status(), response_body_text(res).await.unwrap())
    }

    async fn streams(&self, kind: &str) -> Vec<serde_json::Value> {
        let (status, body) =
            self.get(&format!("/player_api.php?username=alice&password=pass&action=get_{kind}_streams")).await;
        assert_eq!(status, StatusCode::OK);
        serde_json::from_str(&body).unwrap()
    }

    async fn table(&self, vid: &str) -> ShortEpgResultDto {
        let (status, body) = self
            .get(&format!("/player_api.php?username=alice&password=pass&action=get_simple_data_table&stream_id={vid}"))
            .await;
        assert_eq!(status, StatusCode::OK);
        serde_json::from_str(&body).unwrap()
    }

    async fn xmltv(&self) -> String {
        let (status, xml) = self.get("/xmltv.php?username=alice&password=pass").await;
        assert_eq!(status, StatusCode::OK);
        xml
    }

    async fn guide_at(&self, uri: &str) -> XmlGuide {
        let (status, body) = self.get(uri).await;
        assert_eq!(status, StatusCode::OK);
        quick_xml::de::from_str(&body).unwrap()
    }

    async fn assert_replay(&self, vid: &str, start: &str, expected: Option<&str>) {
        for uri in replay_routes(vid, start) {
            let (status, body) = self.get(&uri).await;
            if let Some(movie_bytes) = expected {
                assert_eq!(status, StatusCode::PARTIAL_CONTENT, "{uri}");
                assert_eq!(body, movie_bytes, "{uri}");
            } else {
                assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
            }
        }
    }

    async fn assert_vod_categories_match_streams(&self, expected: &[&str]) {
        let films = self.streams("vod").await;
        let (status, body) = self.get("/player_api.php?username=alice&password=pass&action=get_vod_categories").await;
        assert_eq!(status, StatusCode::OK);
        let categories: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        let ids = |rows: &[serde_json::Value]| -> BTreeSet<String> {
            rows.iter().map(|row| row["category_id"].as_str().unwrap().to_owned()).collect()
        };
        let names: BTreeSet<_> = categories.iter().map(|row| row["category_name"].as_str().unwrap()).collect();
        assert_eq!(categories.len(), expected.len());
        assert_eq!(names, expected.iter().copied().collect());
        assert_eq!(ids(&categories), ids(&films));
    }

    async fn assert_movie_access(&self, movie_id: u64, available: bool) {
        let (status, info) = self
            .get(&format!("/player_api.php?username=alice&password=pass&action=get_vod_info&vod_id={movie_id}"))
            .await;
        assert_eq!(status, StatusCode::OK);
        let info: serde_json::Value = serde_json::from_str(&info).unwrap();
        assert_eq!(info["movie_data"]["stream_id"].as_u64(), available.then_some(movie_id));
        let (status, body) = self.get(&format!("/movie/alice/pass/{movie_id}")).await;
        if available {
            assert_eq!(status, StatusCode::PARTIAL_CONTENT);
            assert_eq!(body, "feature");
        } else {
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
    }
}

fn router(
    app: &Arc<AppState>,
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
    xtream_api_register().merge(xmltv_api_register()).merge(m3u_api_register()).with_state(Arc::clone(app))
}

fn replay_routes(vid: &str, start: &str) -> [String; 2] {
    let start = start.replace(' ', "%20");
    [
        format!("/timeshift/alice/pass/30/{start}/{vid}.ts"),
        format!("/timeshift.php?username=alice&password=pass&duration=30&stream={vid}.ts&start={start}"),
    ]
}

fn loopback_client() -> reqwest::Client { reqwest::Client::builder().no_proxy().build().unwrap() }

#[track_caller]
fn movie_properties(item: &mut XtreamPlaylistItem) -> &mut VideoStreamProperties {
    let Some(StreamProperties::Video(video)) = &mut item.additional_properties else { panic!("expected a movie") };
    video
}

fn add_second_edition(movie: &mut XtreamPlaylistItem, inputs: &mut Vec<ConfigInput>) {
    movie.input_name = "second edition".into();
    inputs.push(ConfigInput { name: movie.input_name.clone(), ..inputs[1].clone() });
    movie_properties(movie).tmdb = Some(1_356_670);
}

#[tokio::test]
async fn vod_catchup_round_trips_shifted_table_and_xmltv_keys() {
    let t = chrono::Utc::now().timestamp() / 60 * 60 - 7200 + 30;
    let mut fix = Fixture::new(&[(t, t + 1800, "movie/1356670"), (t + 3600, t + 5400, "movie/71")]).await;
    fix.set_router(Some("+1:00"), Some("-2:00"), None);
    let film = &fix.table(&fix.vid).await.epg_listings[0];
    assert_eq!(film.has_archive, Some(1));
    assert_eq!(film.start_timestamp, t.to_string());
    assert_eq!(film.stop_timestamp, (t + 1800).to_string());
    let local = chrono::DateTime::from_timestamp(t + 3600, 0).unwrap();
    assert_eq!(film.start, local.format("%Y-%m-%d %H:%M:%S").to_string());
    assert!(fix.xmltv().await.contains(&format!("catchup-id=\"{t}\"")));
    for key in [&film.start_timestamp, &film.start, &local.format("%Y-%m-%d:%H-%M").to_string()] {
        fix.assert_replay(&fix.vid, key, Some("feature")).await;
    }
}

#[tokio::test]
async fn single_channel_timeshift_limit_uses_the_shifted_start() {
    let now = chrono::Utc::now().timestamp();
    let mut fix = Fixture::with_config(&[(now - 7200, now - 3600, "movie/71")], |target, items, _, _| {
        // Without a configured VOD replay the request stays on the provider path.
        target.options.get_or_insert_with(Default::default).epg_output.vod_catchup.clear();
        let live = &mut items[0];
        live.additional_properties = Some(StreamProperties::Live(Box::new(shared::model::LiveStreamProperties {
            tv_archive: Some(1),
            tv_archive_duration: Some(7),
            ..Default::default()
        })));
        if let Some(StreamProperties::Live(props)) = live.additional_properties.as_mut() {
            assert!(props.set_catchup_days(1));
        }
    })
    .await;
    fix.set_router(None, Some("-2:00"), None);
    // The raw start is inside the one-day limit; the shifted start the provider
    // request uses is two hours older and outside it.
    let raw_inside = (now - 23 * 3600).to_string();
    let (status, _) = fix.get(&replay_routes(&fix.vid, &raw_inside)[0]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    fix.set_router(None, Some("+2:00"), None);
    // The raw start is outside the limit; the shifted start is inside it, so the
    // request must not be refused as unavailable.
    let raw_outside = (now - 25 * 3600).to_string();
    let (status, _) = fix.get(&replay_routes(&fix.vid, &raw_outside)[0]).await;
    assert_ne!(status, StatusCode::NOT_FOUND, "shifted start inside the limit must reach the provider");
}

#[tokio::test]
async fn vod_catchup_airing_slots_and_replay_keys() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let minute_fmt = |ts| chrono::DateTime::from_timestamp(ts, 0).unwrap().format("%Y-%m-%d:%H-%M").to_string();
    let t_min = chrono::Utc::now().timestamp() / 60 * 60 - 7200;
    let t_sec = t_min + 30;

    // 1. Minute precision does not play the previous movie ending inside the same minute.
    let fix = Fixture::new(&[(t_sec - 1800, t_sec, "movie/71"), (t_sec, t_sec + 1800, "movie/1356670")]).await;
    let film = &fix.table(&fix.vid).await.epg_listings[1];
    for (key, expected) in [
        ((t_sec - 1).to_string(), Some("preview")),
        (film.start_timestamp.clone(), Some("feature")),
        (minute_fmt(t_sec), Some("feature")),
        (film.start.clone(), Some("feature")),
    ] {
        fix.assert_replay(&fix.vid, &key, expected).await;
    }

    // 2. Duplicate starts + 3. Unlinked programme sharing a start time.
    let t = chrono::Utc::now().timestamp() - 7200;
    for (airings, titles, flags, live_days, present, absent, probes) in [
        (
            vec![
                (t_min, t_min + 120, "movie/1356670"),
                (t_min, t_min + 300, "movie/42"),
                (t_min + 600, t_min + 720, "movie/71"),
                (t_min + 600, t_min + 900, "movie/1356670"),
                (t_min + 1205, t_min + 1220, "movie/71"),
                (t_min + 1220, t_min + 1270, "movie/1356670"),
            ],
            vec![],
            vec![1, 0, 0, 0, 1, 1],
            None,
            vec![t_min],
            vec![t_min + 600],
            vec![
                (t_min.to_string(), Some("feature")),
                ((t_min + 119).to_string(), Some("feature")),
                ((t_min + 120).to_string(), None),
                ((t_min + 600).to_string(), None),
                ((t_min + 720).to_string(), None),
                (minute_fmt(t_min + 1200), None),
                ((t_min + 1220).to_string(), Some("feature")),
            ],
        ),
        (
            vec![(t, t + 1800, ""), (t, t + 1800, "movie/1356670")],
            vec![("Noticias", false), ("Película B", true)],
            vec![0, 1],
            Some(7),
            vec![],
            vec![],
            vec![(t.to_string(), Some("feature"))],
        ),
    ] {
        let fix = Fixture::with_config(&airings, |_, _, _, guide| {
            for (p, (title, _)) in guide.programmes.iter_mut().zip(&titles) {
                p.title = Some((*title).into());
            }
        })
        .await;
        if let Some(days) = live_days {
            assert_eq!(fix.streams("live").await[0]["tv_archive_duration"], days);
        }
        let rows = fix.table(&fix.vid).await.epg_listings;
        assert_eq!(rows.iter().map(|r| r.has_archive.unwrap()).collect::<Vec<_>>(), flags);
        let xml = fix.xmltv().await;
        for id in present {
            assert_eq!(xml.matches(&format!("catchup-id=\"{id}\"")).count(), 1);
        }
        for id in absent {
            assert!(!xml.contains(&format!("catchup-id=\"{id}\"")));
        }
        if !titles.is_empty() {
            let guide: XmlGuide = quick_xml::de::from_str(&xml).unwrap();
            assert_eq!(guide.programme.len(), titles.len());
            for (i, (title, playable)) in titles.into_iter().enumerate() {
                assert_eq!(rows[i].title, STANDARD.encode(title));
                assert_eq!(guide.programme[i].title, title);
                assert_eq!(guide.programme[i].replay, playable.then(|| t.to_string()));
            }
        }
        for (key, expected) in probes {
            fix.assert_replay(&fix.vid, &key, expected).await;
        }
    }
}

#[tokio::test]
async fn vod_catchup_exact_interval_conflict_is_resolved_after_movie_visibility() {
    let t = chrono::Utc::now().timestamp() - 7200;
    let fix =
        Fixture::new(&[(t, t + 120, "movie/71"), (t, t + 120, "movie/1356670"), (t + 300, t + 420, "movie/1356670")])
            .await;
    for (group, flags, bytes) in [(None, [0, 0], None), (Some("Movies"), [0, 1], Some("feature"))] {
        if let Some(name) = group {
            fix.bouquet("vod", name);
        }
        let rows = fix.table(&fix.vid).await.epg_listings;
        assert_eq!(rows.len(), 3);
        assert_eq!([rows[0].has_archive.unwrap(), rows[1].has_archive.unwrap()], flags);
        assert_eq!(fix.xmltv().await.matches(&format!("catchup-id=\"{t}\"")).count(), usize::from(bytes.is_some()));
        fix.assert_replay(&fix.vid, &t.to_string(), bytes).await;
    }
}

#[tokio::test]
async fn vod_catchup_live_bouquet_controls_xmltv_table_and_both_replay_routes() {
    let now = chrono::Utc::now().timestamp();
    let t = now - 7200;
    let fix = Fixture::new(&[(t, t + 1800, "movie/1356670"), (now - 60, now + 1800, "movie/71")]).await;
    for (name, visible) in [("Sports", true), ("News", false)] {
        fix.bouquet("live", name);
        let channels = fix.streams("live").await;
        assert_eq!(channels.len(), usize::from(visible));
        if visible {
            assert_eq!(channels[0]["tv_archive_duration"], 7);
        }
        let (status, body) = fix
            .get(&format!(
                "/player_api.php?username=alice&password=pass&action=get_simple_data_table&stream_id={}&limit=1",
                fix.vid
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let row = &serde_json::from_str::<ShortEpgResultDto>(&body).unwrap().epg_listings[0];
        assert_eq!(row.has_archive, Some(u8::from(visible)));
        assert_eq!(row.now_playing, Some(u8::from(!visible)), "no playable archive must start at current programme");
        let xml = fix.xmltv().await;
        assert!(xml.contains("<programme "));
        assert_eq!(xml.contains(&format!("catchup-id=\"{t}\"")), visible);
        fix.assert_replay(&fix.vid, &t.to_string(), visible.then_some("feature")).await;

        let expected = if visible { StatusCode::BAD_REQUEST } else { StatusCode::NOT_FOUND };
        for uri in replay_routes(&fix.vid, "invalid-start") {
            assert_eq!(fix.response(&uri).await.status(), expected, "{uri}");
        }
    }
}

#[tokio::test]
async fn vod_catchup_retained_movies_need_a_current_vod_input() {
    #[derive(Debug, Clone, Copy)]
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
    for (replay_enabled, states) in [
        (true, &[Active, AllSkipVod, SkipVod, Removed, Detached, Disabled, Active][..]),
        (false, &[Active, Disabled, Active][..]),
    ] {
        for memory in [false, true] {
            let fix = Fixture::with_config(if replay_enabled { &airings } else { &[] }, |target, _, _, _| {
                target.use_memory_cache = memory;
                if !replay_enabled {
                    target.options.as_mut().unwrap().epg_output.vod_catchup.clear();
                }
            })
            .await;
            let movie_id = fix.streams("vod").await.iter().find(|m| m["tmdb"] == "1356670").unwrap()["stream_id"]
                .as_u64()
                .unwrap();
            for &state in states {
                fix.reset_sources_with(|sources| {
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
                });
                let available = matches!(state, Active);
                if replay_enabled {
                    assert_eq!(!fix.streams("vod").await.is_empty(), available, "{state:?}, memory={memory}");
                } else {
                    fix.assert_vod_categories_match_streams(if available { &["Movies", "Previews"] } else { &[] })
                        .await;
                }
                fix.assert_movie_access(movie_id, available).await;
                if replay_enabled {
                    assert_eq!(fix.streams("live").await[0]["tv_archive_duration"], if available { 7 } else { 0 });
                    let rows = fix.table(&fix.vid).await.epg_listings;
                    assert_eq!(rows[0].has_archive, Some(u8::from(available)));
                    assert_eq!(rows[0].now_playing, Some(u8::from(!available)));
                    assert_eq!(fix.xmltv().await.contains(&format!("catchup-id=\"{t}\"")), available);
                    fix.assert_replay(&fix.vid, &t.to_string(), available.then_some("feature")).await;
                }
            }
        }
    }
}

#[tokio::test]
async fn vod_catchup_member_and_alias_replay_the_published_group_epg() {
    use crate::repository::{get_target_storage_path, FailoverGroupRecord, FailoverGroupStore, GroupMember};
    use shared::model::{FailoverGroupOrigin, FailoverGroupPolicy, FailoverGroupsTargetConfig, VirtualId};
    let t = chrono::Utc::now().timestamp() - 7200;
    let fix = Fixture::with_config(&[(t, t + 1800, "movie/1356670")], |target, _, _, _| {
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
    let group_vid = VirtualId::new(fix.vid.parse().unwrap());
    let (member_vid, alias_vid) = (VirtualId::new(9001), VirtualId::new(9002));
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
            group: None,
        }],
    };
    let path = get_target_storage_path(&fix.app.app_config.config.load(), &fix.target.name).unwrap();
    fix.bouquet("live", "Favourites");
    let listed = fix.streams("live").await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["tv_archive_duration"], 7);
    let favourite = VirtualId::new(serde_json::from_value(listed[0]["stream_id"].clone()).unwrap());
    assert_ne!(favourite, group_vid);
    FailoverGroupStore::write(&path, &[group], &[(alias_vid, group_vid), (favourite, group_vid)], None).unwrap();
    fix.app.playlists.bump_failover_group_generation(&fix.target.name);
    assert_eq!(fix.table(&favourite.to_string()).await.epg_listings[0].has_archive, Some(1));
    fix.assert_replay(&favourite.to_string(), &t.to_string(), Some("feature")).await;
    fix.assert_replay(&group_vid.to_string(), &t.to_string(), None).await;
    fix.bouquet("live", "Sports");
    fix.assert_replay(&favourite.to_string(), &t.to_string(), None).await;
    for id in [group_vid, member_vid, alias_vid] {
        fix.assert_replay(&id.to_string(), &t.to_string(), Some("feature")).await;
    }
    fix.bouquet("live", "News");
    fix.assert_replay(&member_vid.to_string(), &t.to_string(), None).await;
}

#[tokio::test]
async fn vod_catchup_and_ordinary_movies_preserve_the_upstream_suffix() {
    use shared::model::{InputType, PlaylistItemType};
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
            let fix = Fixture::with_config(&[(t, t + 1800, "movie/1356670")], |target, [_, movie, _], inputs, _| {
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
            let movies = fix.streams("vod").await;
            let movie = movies.iter().find(|m| m["tmdb"] == "1356670").unwrap();
            assert_eq!(movie["container_extension"], advertised);
            let mut uris: Vec<_> =
                client_suffixes.iter().map(|ext| format!("/movie/alice/pass/{}{ext}", movie["stream_id"])).collect();
            if replay_enabled {
                uris.extend(replay_routes(&fix.vid, &t.to_string()));
            }
            for uri in uris {
                let res = fix.response(&uri).await;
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
    use shared::model::InputType;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let t = chrono::Utc::now().timestamp() - 7200;
    let fix = Fixture::with_config(&[(t, t + 1800, "movie/1356670")], |_, [live, _, _], inputs, _| {
        let (provider, input) = (m3u_timeshift_item(), m3u_timeshift_input());
        live.input_name = input.name.clone();
        live.url = provider.url;
        live.additional_properties = provider.additional_properties;
        inputs[0] = ConfigInput { id: 1, enabled: true, ..input };
    })
    .await;
    let start = t.to_string();
    fix.assert_replay(&fix.vid, &start, Some("feature")).await;
    std::fs::remove_file(fix.epg_path()).unwrap();
    fix.assert_replay(&fix.vid, &start, None).await;
    fix.set_vod_catchup(&[]);
    for uri in replay_routes(&fix.vid, &start) {
        let res = fix.response(&uri).await;
        assert!(res.status().is_redirection(), "{uri}: {}", res.status());
        assert_eq!(res.headers()[header::LOCATION], format!("http://provider.example/channel/video-{t}-1800.m3u8"));
    }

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
    let fix = Fixture::with_config(&[(t, t + 1800, "movie/1356670")], |_, [live, _, _], inputs, _| {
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
    std::fs::remove_file(fix.epg_path()).unwrap();
    fix.app.http_clients.default.store(Arc::new(loopback_client()));
    let guide_url =
        |action| format!("/player_api.php?username=alice&password=pass&action={action}&stream_id={}", fix.vid);
    for action in ["get_short_epg", "get_simple_data_table"] {
        let (status, body) = fix.get(&guide_url(action)).await;
        assert_eq!(status, StatusCode::OK, "{action}");
        assert!(serde_json::from_str::<ShortEpgResultDto>(&body).unwrap().epg_listings.is_empty(), "{action}");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    fix.set_vod_catchup(&[]);
    let short = fix.response(&guide_url("get_short_epg")).await;
    assert_eq!(short.status(), StatusCode::FOUND);
    assert_eq!(
        short.headers()[header::LOCATION],
        format!("{base}/player_api.php?username=u&password=p&action=get_short_epg&stream_id=101")
    );
    let (status, body) = fix.get(&guide_url("get_simple_data_table")).await;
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
    let mut fix = Fixture::from_parts(dir, app, target, "100".into());
    fix.set_router(Some("-2:00"), Some("+1:00"), None);
    for uri in replay_routes("100", "1704067200") {
        let res = fix.response(&uri).await;
        assert!(res.status().is_redirection(), "{} for {uri}", res.status());
        assert_eq!(res.headers()[header::LOCATION], "http://provider.example/channel/video-1704070800-1800.m3u8");
    }
}

#[tokio::test]
async fn switched_off_live_channel_stays_off_with_epg_replay_configured() {
    use shared::model::LiveStreamProperties;

    let t = chrono::Utc::now().timestamp() - 7200;
    let fix = Fixture::with_config(&[(t, t + 1800, "movie/1356670")], |target, items, _, _| {
        target.output.push(crate::model::TargetOutput::M3u(tuliprox_core::model::M3uTargetOutput::default()));
        items[0].additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
            tv_archive: Some(0),
            tv_archive_duration: Some(0),
            catchup_disabled: true,
            ..LiveStreamProperties::default()
        })));
    })
    .await;

    let channels = fix.streams("live").await;
    assert_eq!(channels[0]["tv_archive"], 0);
    assert_eq!(channels[0]["tv_archive_duration"], 0);
    fix.assert_replay(&fix.vid, &t.to_string(), None).await;

    let vid: u32 = fix.vid.parse().unwrap();
    let secret = fix.app.get_encrypt_secret();
    let token = crate::iptv::m3u::encode_m3u_catchup_token(
        &secret,
        &crate::iptv::m3u::M3uCatchupToken { username: "alice".into(), target_id: fix.target.id, virtual_id: vid },
    )
    .expect("catchup token");
    let res = fix.response(&format!("/m3u-catchup/{token}?v0={t}&v1=1800")).await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn switched_off_channel_returns_empty_catchup_table() {
    use shared::model::LiveStreamProperties;

    let t = chrono::Utc::now().timestamp() - 7200;
    let fix = Fixture::with_config(&[(t, t + 1800, "movie/1356670")], |_, items, _, _| {
        items[0].additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
            tv_archive: Some(0),
            tv_archive_duration: Some(0),
            catchup_disabled: true,
            ..LiveStreamProperties::default()
        })));
    })
    .await;

    let channels = fix.streams("live").await;
    assert_eq!(channels[0]["tv_archive"], 0);
    let table = fix.table(&fix.vid).await;
    assert_eq!(table.epg_listings.len(), 0);
}

#[tokio::test]
async fn provider_zero_archive_without_marker_keeps_epg_replay() {
    use shared::model::LiveStreamProperties;

    let t = chrono::Utc::now().timestamp() - 7200;
    let fix = Fixture::with_config(&[(t, t + 1800, "movie/1356670")], |_, items, _, _| {
        items[0].additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
            tv_archive: Some(0),
            tv_archive_duration: Some(0),
            ..LiveStreamProperties::default()
        })));
    })
    .await;

    let channels = fix.streams("live").await;
    assert_eq!(channels[0]["tv_archive"], 1);
    assert_eq!(channels[0]["tv_archive_duration"], 7);
    fix.assert_replay(&fix.vid, &t.to_string(), Some("feature")).await;
}
