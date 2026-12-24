//! Unified search of the caller under `/api/v1/me/search`.
//!
//! One query over the live channels, movies, and series of the caller
//! target that the caller may see, answered from the stored playlist
//! only. A kind whose cluster the caller may not see is not read and
//! answers empty. Pictures are relative sealed web UI resource
//! addresses, as in the catalog. No provider is contacted.

use super::me_catalog_api::{
    chosen_groups, error_response, forbidden, scan_catalog_records, title_dto, web_player_allowed, CatalogAccess,
    CatalogKind, CatalogPictures, CatalogRecord, CatalogRecordRef,
};
use crate::api::{
    auth_middleware::ApiUserContext,
    endpoints::{hls_api::user_allows_entry_filter, v1_api_playlist::inspect_common::CaseInsensitiveNeedle},
    model::AppState,
};
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::Deserialize;
use shared::{
    error::TuliproxError,
    model::{
        archive_info, CatalogTitleDto, ClusterFlags, MeSearchDto, SearchChannelDto, StreamProperties, XtreamCluster,
    },
};
use std::sync::Arc;
use tuliprox_core::model::ProxyUserCredentials;
use tuliprox_repository::UserBouquetFilter;

const SEARCH_DEFAULT_LIMIT: usize = 20;
const SEARCH_MAX_LIMIT: usize = 50;

#[derive(Debug, Default, Deserialize)]
pub struct MeSearchQuery {
    pub q: Option<String>,
    pub limit: Option<usize>,
}

/// Whether the caller may see live channels: the live cluster right of the
/// user and no target skip of the live cluster.
fn live_allowed(app_state: &AppState, api_user: &ApiUserContext) -> bool {
    api_user.user.allows_cluster(XtreamCluster::Live)
        && !app_state.app_config.skipped_playlist_clusters(&api_user.target.name).contains(ClusterFlags::Live)
}

/// Whether one live record may be seen by the caller under the search text:
/// a live item of a chosen group the content filter allows, matching name or title.
fn live_visible(
    user: &ProxyUserCredentials,
    groups: Option<&UserBouquetFilter>,
    view: CatalogRecordRef<'_>,
    needle: &CaseInsensitiveNeedle,
) -> bool {
    let item_type = view.item_type();
    item_type.is_cluster(XtreamCluster::Live)
        && user.allows_item_type(item_type)
        && groups.is_none_or(|groups| groups.allows(view.group()))
        && (needle.is_in(view.name()) || needle.is_in(view.title()))
        && (user.t_filter.is_none() || user_allows_entry_filter(user, &view))
}

fn channel_logo(record: &CatalogRecord, pictures: &CatalogPictures) -> Option<String> {
    let stream_icon = match record.properties() {
        Some(StreamProperties::Live(live)) => live.stream_icon.as_ref(),
        _ => "",
    };
    [record.logo(), record.logo_small(), stream_icon].into_iter().find_map(|raw| pictures.seal(raw))
}

fn search_channel_dto(record: &CatalogRecord, pictures: &CatalogPictures) -> SearchChannelDto {
    let name = if record.name().is_empty() { record.title() } else { record.name() };
    SearchChannelDto {
        virtual_id: record.virtual_id(),
        name: name.to_string(),
        channel_no: record.channel_no(),
        logo: channel_logo(record, pictures),
        group: record.group().to_string(),
        epg_channel_id: record.epg_channel_id().filter(|id| !id.is_empty()).map(ToString::to_string),
        has_catchup: archive_info(record.properties(), record.time_shift()).0,
    }
}

/// Collects up to `limit` matching records of one catalog kind, stopping
/// as soon as the limit is reached. A kind the caller may not see is not read.
async fn scan_search_titles(
    app_state: &AppState,
    api_user: &ApiUserContext,
    kind: CatalogKind,
    needle: &CaseInsensitiveNeedle,
    limit: usize,
) -> Result<Vec<CatalogRecord>, TuliproxError> {
    let access = CatalogAccess::new(app_state, api_user, kind).await;
    if !access.cluster_allowed() {
        return Ok(Vec::new());
    }
    let mut records = Vec::with_capacity(limit);
    scan_catalog_records(app_state, api_user, access.cluster(), |view| {
        if !view.matches(&access, None, Some(needle), false) {
            return true;
        }
        if records.len() >= limit {
            return false;
        }
        records.push(CatalogRecord::from(view));
        records.len() < limit
    })
    .await?;
    Ok(records)
}

/// Collects up to `limit` matching live records, stopping as soon as the
/// limit is reached. Live channels are not read when the caller may not see them.
async fn scan_search_live(
    app_state: &AppState,
    api_user: &ApiUserContext,
    needle: &CaseInsensitiveNeedle,
    limit: usize,
) -> Result<Vec<CatalogRecord>, TuliproxError> {
    if !live_allowed(app_state, api_user) {
        return Ok(Vec::new());
    }
    let groups = chosen_groups(app_state, api_user, XtreamCluster::Live).await;
    let mut records = Vec::with_capacity(limit);
    scan_catalog_records(app_state, api_user, XtreamCluster::Live, |view| {
        if !live_visible(&api_user.user, groups.as_ref(), view, needle) {
            return true;
        }
        if records.len() >= limit {
            return false;
        }
        records.push(CatalogRecord::from(view));
        records.len() < limit
    })
    .await?;
    Ok(records)
}

pub async fn get_me_search(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Query(query): Query<MeSearchQuery>,
) -> Response {
    if !web_player_allowed(&api_user) {
        return forbidden();
    }
    let q = query.q.as_deref().map_or("", str::trim);
    if q.chars().count() < 2 {
        return error_response(StatusCode::BAD_REQUEST, "invalid_query");
    }
    let Some(needle) = CaseInsensitiveNeedle::new(Some(q)) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_query");
    };
    let limit = query.limit.unwrap_or(SEARCH_DEFAULT_LIMIT).clamp(1, SEARCH_MAX_LIMIT);
    let pictures = CatalogPictures::new(&app_state);
    let replace_rating = app_state.app_config.config.load().replace_xtream_rating();
    let failed = || error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed_reading_search");
    let Ok(live_records) = scan_search_live(&app_state, &api_user, &needle, limit).await else {
        return failed();
    };
    let Ok(movie_records) = scan_search_titles(&app_state, &api_user, CatalogKind::Movies, &needle, limit).await else {
        return failed();
    };
    let Ok(series_records) = scan_search_titles(&app_state, &api_user, CatalogKind::Series, &needle, limit).await
    else {
        return failed();
    };
    let titles = |records: &[CatalogRecord]| -> Vec<CatalogTitleDto> {
        records.iter().map(|record| title_dto(record, &pictures, replace_rating)).collect()
    };
    Json(MeSearchDto {
        live: live_records.iter().map(|record| search_channel_dto(record, &pictures)).collect(),
        movies: titles(&movie_records),
        series: titles(&series_records),
    })
    .into_response()
}

/// Registers the search route under `/me` of the player API.
pub fn me_search_api_router() -> Router<Arc<AppState>> { Router::new().route("/search", get(get_me_search)) }

#[cfg(test)]
#[allow(clippy::too_many_lines)]
mod tests {
    use super::*;
    use crate::{
        api::model::create_test_app_state,
        auth::create_jwt_api_user,
        model::{ApiProxyConfig, Config, ConfigInput, ConfigSource, ConfigTarget, SourcesConfig},
    };
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
    };
    use serde_json::{json, Value};
    use shared::model::{
        ApiProxyConfigDto, ApiProxyServerInfoDto, ClusterFlags, LiveStreamProperties, M3uPlaylistItem,
        M3uTargetOutputDto, PlayerFeaturesDto, PlaylistItemType, ProxyUserCredentialsDto, SeriesStreamProperties,
        TargetUserDto, UserId, VideoStreamProperties, VirtualId, WebAuthConfigDto, WebUiConfigDto, XtreamPlaylistItem,
        XtreamTargetOutputDto,
    };
    use std::net::SocketAddr;
    use tempfile::TempDir;
    use tower::ServiceExt;
    use tuliprox_core::model::{M3uTargetOutput, TargetOutput, XtreamTargetOutput};
    use tuliprox_repository::{
        bplustree::BPlusTree, get_target_storage_path, m3u_get_file_path_for_db, xtream_get_file_path,
        xtream_get_storage_path, PlaylistXtreamStorage, TargetPlaylistStorage,
    };

    struct SearchTestEnv {
        _dir: TempDir,
        app_state: Arc<AppState>,
        alice_token: String,
        bob_token: String,
        carol_token: String,
        dave_token: String,
        eve_token: String,
    }

    fn search_target(id: u16, name: &str, xtream: bool) -> Arc<ConfigTarget> {
        let mut output = Vec::new();
        if xtream {
            output.push(TargetOutput::Xtream(XtreamTargetOutput::from(&XtreamTargetOutputDto::default())));
        }
        output.push(TargetOutput::M3u(M3uTargetOutput::from(&M3uTargetOutputDto::default())));
        Arc::new(ConfigTarget {
            managed_channels: Vec::new(),
            curation: None,
            id,
            enabled: true,
            name: name.into(),
            options: None,
            sort: None,
            filter: tuliprox_core::model::StagedFilter::default(),
            output,
            rename: None,
            mapping_ids: None,
            mapping: Arc::default(),
            favourites: None,
            processing_order: shared::model::ProcessingOrder::default(),
            execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
        })
    }

    fn credentials(username: &str, web_player: bool) -> ProxyUserCredentialsDto {
        ProxyUserCredentialsDto {
            username: username.into(),
            password: "pass".into(),
            ui_enabled: true,
            max_connections: 5,
            player_features: Some(PlayerFeaturesDto { web_player: Some(web_player), ..Default::default() }),
            ..Default::default()
        }
    }

    fn setup_search_env() -> SearchTestEnv {
        let dir = TempDir::new().unwrap();
        let web_auth_dto = WebAuthConfigDto {
            enabled: true,
            issuer: "test".into(),
            secret: "test-secret".into(),
            ..Default::default()
        };
        let web_ui_dto = WebUiConfigDto {
            enabled: true,
            auth: Some(web_auth_dto.clone()),
            user_ui_enabled: true,
            ..Default::default()
        };
        let config = Config {
            storage_dir: dir.path().to_string_lossy().to_string(),
            user_config_dir: Some(dir.path().join("users").to_string_lossy().to_string()),
            web_ui: Some((&web_ui_dto).into()),
            ..Default::default()
        };
        let app_state = create_test_app_state(config);
        let main_target = search_target(1, "main", true);
        let m3u_target = search_target(2, "m3uonly", false);
        let provider = ConfigInput { id: 1, name: "provider".into(), enabled: true, ..Default::default() };
        let sources = SourcesConfig {
            inputs: vec![Arc::new(provider)],
            sources: vec![
                ConfigSource { inputs: vec!["provider".into()], targets: vec![Arc::clone(&main_target)] },
                ConfigSource { inputs: Vec::new(), targets: vec![m3u_target] },
            ],
            ..Default::default()
        };
        app_state.app_config.sources.store(Arc::new(sources));

        let mut alice = credentials("alice", true);
        alice.filter = Some("Group = \"Movies\"".into());
        let mut dave = credentials("dave", true);
        dave.output_clusters = Some(ClusterFlags::Vod);
        let api_proxy_dto = ApiProxyConfigDto {
            server: vec![ApiProxyServerInfoDto {
                name: "default".into(),
                protocol: "http".into(),
                host: "localhost".into(),
                port: Some("8080".into()),
                timezone: "UTC".into(),
                message: String::new(),
                path: None,
            }],
            user: vec![
                TargetUserDto {
                    target: "main".into(),
                    credentials: vec![alice, credentials("bob", true), credentials("carol", false), dave],
                },
                TargetUserDto { target: "m3uonly".into(), credentials: vec![credentials("eve", true)] },
            ],
            ..Default::default()
        };
        let mut api_proxy = ApiProxyConfig::from(&api_proxy_dto);
        for tu in &mut api_proxy.user {
            for cred in &mut tu.credentials {
                Arc::make_mut(cred).resolve_plan(&std::collections::HashMap::new());
            }
        }
        app_state.app_config.set_api_proxy(api_proxy).unwrap();

        let web_auth = app_state.app_config.config.load().web_ui.as_ref().unwrap().auth.as_ref().unwrap().clone();
        let token = |name: &str| create_jwt_api_user(&web_auth, name, UserId::api(name)).unwrap();
        SearchTestEnv {
            _dir: dir,
            app_state,
            alice_token: token("alice"),
            bob_token: token("bob"),
            carol_token: token("carol"),
            dave_token: token("dave"),
            eve_token: token("eve"),
        }
    }

    fn mock_peer() -> axum::extract::connect_info::MockConnectInfo<SocketAddr> {
        axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345)))
    }

    fn search_router(env: &SearchTestEnv) -> axum::Router<()> {
        crate::api::endpoints::me_player_api::me_player_api_register("")
            .layer(mock_peer())
            .with_state(Arc::clone(&env.app_state))
    }

    async fn request(router: &axum::Router<()>, method: &str, uri: &str, token: &str) -> (StatusCode, Vec<u8>) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let res = router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = to_bytes(res.into_body(), 262_144).await.unwrap().to_vec();
        (status, bytes)
    }

    fn poster_url(vid: u32) -> String { format!("http://192.168.1.20/poster{vid}.jpg") }

    fn opened_picture(env: &SearchTestEnv, picture: &str) -> String {
        assert!(picture.starts_with("/api/v1/playlist/resource/"), "picture must be relative sealed: {picture}");
        assert!(!picture.contains("bob"), "picture must not carry a user name: {picture}");
        assert!(!picture.contains("/pass/"), "picture must not carry a password: {picture}");
        let token = picture.strip_prefix("/api/v1/playlist/resource/").unwrap();
        shared::utils::open_web_ui_resource_url(&env.app_state.get_encrypt_secret(), token).unwrap()
    }

    fn live_item(
        vid: u32,
        group: &str,
        name: &str,
        ordinal: u32,
        channel_no: u32,
        catchup: bool,
    ) -> XtreamPlaylistItem {
        XtreamPlaylistItem {
            virtual_id: VirtualId::new(vid),
            provider_id: vid,
            name: Arc::from(name),
            logo: Arc::from(poster_url(vid).as_str()),
            logo_small: Arc::from(""),
            group: Arc::from(group),
            title: Arc::from(name),
            parent_code: Arc::from(""),
            rec: Arc::from(""),
            url: Arc::from(format!("https://provider.example/live/{vid}")),
            epg_channel_id: Some(Arc::from(format!("{vid}.example.com"))),
            xtream_cluster: XtreamCluster::Live,
            additional_properties: Some(StreamProperties::Live(Box::new(LiveStreamProperties {
                name: Arc::from(name),
                stream_icon: Arc::from(poster_url(vid).as_str()),
                tv_archive: catchup.then_some(7),
                ..Default::default()
            }))),
            item_type: PlaylistItemType::Live,
            category_id: 1,
            input_name: Arc::from("provider"),
            channel_no,
            source_ordinal: ordinal,
            input_stream_id: Arc::from(vid.to_string()),
            upstream_user_agent: None,
            input_url: Arc::from(""),
        }
    }

    fn movie_item(vid: u32, group: &str, title: &str, ordinal: u32) -> XtreamPlaylistItem {
        XtreamPlaylistItem {
            virtual_id: VirtualId::new(vid),
            provider_id: vid,
            name: Arc::from(title),
            logo: Arc::from(poster_url(vid).as_str()),
            logo_small: Arc::from(""),
            group: Arc::from(group),
            title: Arc::from(title),
            parent_code: Arc::from(""),
            rec: Arc::from(""),
            url: Arc::from(format!("https://provider.example/movie/{vid}.mkv")),
            epg_channel_id: None,
            xtream_cluster: XtreamCluster::Video,
            additional_properties: Some(StreamProperties::Video(Box::new(VideoStreamProperties {
                name: Arc::from(title),
                stream_id: vid,
                stream_icon: Arc::from(poster_url(vid).as_str()),
                added: Arc::from("1700000000"),
                container_extension: Arc::from("mkv"),
                ..Default::default()
            }))),
            item_type: PlaylistItemType::Video,
            category_id: 10,
            input_name: Arc::from("provider"),
            channel_no: 0,
            source_ordinal: ordinal,
            input_stream_id: Arc::from(vid.to_string()),
            upstream_user_agent: None,
            input_url: Arc::from(""),
        }
    }

    fn series_item(vid: u32, group: &str, title: &str, ordinal: u32) -> XtreamPlaylistItem {
        XtreamPlaylistItem {
            virtual_id: VirtualId::new(vid),
            provider_id: vid,
            name: Arc::from(title),
            logo: Arc::from(poster_url(vid).as_str()),
            logo_small: Arc::from(""),
            group: Arc::from(group),
            title: Arc::from(title),
            parent_code: Arc::from(""),
            rec: Arc::from(""),
            url: Arc::from(format!("https://provider.example/series/{vid}")),
            epg_channel_id: None,
            xtream_cluster: XtreamCluster::Series,
            additional_properties: Some(StreamProperties::Series(Box::new(SeriesStreamProperties {
                name: Arc::from(title),
                series_id: vid,
                cover: Arc::from(poster_url(vid).as_str()),
                rating: 9.0,
                ..Default::default()
            }))),
            item_type: PlaylistItemType::SeriesInfo,
            category_id: 20,
            input_name: Arc::from("provider"),
            channel_no: 0,
            source_ordinal: ordinal,
            input_stream_id: Arc::from(vid.to_string()),
            upstream_user_agent: None,
            input_url: Arc::from(""),
        }
    }

    fn m3u_live_item(vid: u32, group: &str, name: &str, ordinal: u32, chno: u32) -> M3uPlaylistItem {
        M3uPlaylistItem {
            virtual_id: VirtualId::new(vid),
            provider_id: Arc::from(vid.to_string()),
            name: Arc::from(name),
            chno,
            logo: Arc::from(poster_url(vid).as_str()),
            logo_small: Arc::from(""),
            group: Arc::from(group),
            title: Arc::from(name),
            parent_code: Arc::from(""),
            audio_track: Arc::from(""),
            time_shift: Arc::from(""),
            rec: Arc::from(""),
            url: Arc::from(format!("https://provider.example/live/{vid}")),
            epg_channel_id: Some(Arc::from(format!("{vid}.example.com"))),
            input_name: Arc::from("provider"),
            item_type: PlaylistItemType::Live,
            t_stream_url: Arc::from(""),
            t_resource_url: None,
            t_catchup_source: None,
            t_catchup_mode: None,
            source_ordinal: ordinal,
            additional_properties: Some(StreamProperties::Live(Box::new(LiveStreamProperties {
                name: Arc::from(name),
                stream_icon: Arc::from(poster_url(vid).as_str()),
                tv_archive: Some(7),
                ..Default::default()
            }))),
            input_stream_id: Arc::from(vid.to_string()),
            upstream_user_agent: None,
            input_url: Arc::from(""),
        }
    }

    fn m3u_movie_item(vid: u32, group: &str, title: &str, ordinal: u32) -> M3uPlaylistItem {
        let mut item = m3u_live_item(vid, group, title, ordinal, 0);
        item.item_type = PlaylistItemType::Video;
        item.url = Arc::from(format!("https://provider.example/movie/{vid}.mkv"));
        item.epg_channel_id = None;
        item.additional_properties = Some(StreamProperties::Video(Box::new(VideoStreamProperties {
            name: Arc::from(title),
            stream_id: vid,
            stream_icon: Arc::from(poster_url(vid).as_str()),
            added: Arc::from("1700000000"),
            container_extension: Arc::from("mkv"),
            ..Default::default()
        })));
        item
    }

    fn m3u_series_item(vid: u32, group: &str, title: &str, ordinal: u32) -> M3uPlaylistItem {
        let mut item = m3u_live_item(vid, group, title, ordinal, 0);
        item.item_type = PlaylistItemType::SeriesInfo;
        item.url = Arc::from(format!("https://provider.example/series/{vid}"));
        item.epg_channel_id = None;
        item.additional_properties = Some(StreamProperties::Series(Box::new(SeriesStreamProperties {
            name: Arc::from(title),
            series_id: vid,
            cover: Arc::from(poster_url(vid).as_str()),
            rating: 9.0,
            ..Default::default()
        })));
        item
    }

    fn seed_xtream_disk(env: &SearchTestEnv, cluster: XtreamCluster, items: Vec<XtreamPlaylistItem>) {
        let config = env.app_state.app_config.config.load();
        let storage = xtream_get_storage_path(&config, "main").unwrap();
        let path = xtream_get_file_path(&storage, cluster);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut tree = BPlusTree::new();
        for item in items {
            tree.insert(item.virtual_id.get(), item);
        }
        tree.store_with_index(&path, |item: &XtreamPlaylistItem| item.source_ordinal).unwrap();
    }

    fn seed_m3u_disk(env: &SearchTestEnv, items: Vec<M3uPlaylistItem>) {
        let config = env.app_state.app_config.config.load();
        let target_path = get_target_storage_path(&config, "m3uonly").unwrap();
        let path = m3u_get_file_path_for_db(&target_path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut tree = BPlusTree::new();
        for item in items {
            tree.insert(item.virtual_id.get(), item);
        }
        tree.store_with_index(&path, |item: &M3uPlaylistItem| item.source_ordinal).unwrap();
    }

    fn seed_all(env: &SearchTestEnv) {
        seed_xtream_disk(
            env,
            XtreamCluster::Live,
            vec![
                live_item(101, "News", "Alpha News", 2, 10, false),
                live_item(104, "News", "Alpha Two", 1, 11, true),
                live_item(102, "Sports", "Beta Sports", 3, 12, true),
            ],
        );
        seed_xtream_disk(
            env,
            XtreamCluster::Video,
            vec![
                movie_item(201, "Movies", "Alpha Movie", 2),
                movie_item(202, "Movies", "beta Movie", 1),
                movie_item(203, "Docs", "Gamma Doc", 3),
            ],
        );
        seed_xtream_disk(
            env,
            XtreamCluster::Series,
            vec![series_item(301, "Series", "Space Journey", 2), series_item(302, "Series", "Alpha Show", 1)],
        );
    }

    fn search_ids(result: &MeSearchDto) -> (Vec<u32>, Vec<u32>, Vec<u32>) {
        (
            result.live.iter().map(|channel| channel.virtual_id).collect(),
            result.movies.iter().map(|title| title.virtual_id).collect(),
            result.series.iter().map(|title| title.virtual_id).collect(),
        )
    }

    async fn search(router: &axum::Router<()>, uri: &str, token: &str) -> (StatusCode, MeSearchDto) {
        let (status, bytes) = request(router, "GET", uri, token).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn search_live_movies_series_order_limit_and_logo() {
        let env = setup_search_env();
        seed_all(&env);
        let router = search_router(&env);

        // Playlist order per kind, case-insensitive on name and title.
        let (_, result) = search(&router, "/api/v1/me/search?q=alpha", &env.bob_token).await;
        assert_eq!(search_ids(&result), (vec![104, 101], vec![201], vec![302]));
        let first = &result.live[0];
        assert_eq!(first.name, "Alpha Two");
        assert_eq!(first.channel_no, 11);
        assert_eq!(first.group, "News");
        assert_eq!(first.epg_channel_id.as_deref(), Some("104.example.com"));
        assert!(first.has_catchup);
        assert_eq!(opened_picture(&env, first.logo.as_deref().unwrap()), poster_url(104));
        assert!(!result.live[1].has_catchup);
        assert_eq!(opened_picture(&env, result.movies[0].poster.as_deref().unwrap()), poster_url(201));

        let (_, result) = search(&router, "/api/v1/me/search?q=BETA", &env.bob_token).await;
        assert_eq!(search_ids(&result), (vec![102], vec![202], Vec::new()));

        // The limit applies per kind, clamped to 1..50.
        let (_, result) = search(&router, "/api/v1/me/search?q=alpha&limit=1", &env.bob_token).await;
        assert_eq!(search_ids(&result), (vec![104], vec![201], vec![302]));
        let (_, result) = search(&router, "/api/v1/me/search?q=alpha&limit=0", &env.bob_token).await;
        assert_eq!(search_ids(&result), (vec![104], vec![201], vec![302]));
        let (_, result) = search(&router, "/api/v1/me/search?q=alpha&limit=9999", &env.bob_token).await;
        assert_eq!(search_ids(&result), (vec![104, 101], vec![201], vec![302]));

        // The group name alone does not match: Gamma Doc sits in the Docs group.
        let (_, result) = search(&router, "/api/v1/me/search?q=docs", &env.bob_token).await;
        assert_eq!(search_ids(&result), (Vec::new(), Vec::new(), Vec::new()));
        let (_, result) = search(&router, "/api/v1/me/search?q=gamma", &env.bob_token).await;
        assert_eq!(search_ids(&result), (Vec::new(), vec![203], Vec::new()));
    }

    #[tokio::test]
    async fn search_content_filter_clusters_rights_and_parameters() {
        let env = setup_search_env();
        seed_all(&env);
        let router = search_router(&env);

        // Alice sees the Movies group only, in every kind.
        let (_, result) = search(&router, "/api/v1/me/search?q=alpha", &env.alice_token).await;
        assert_eq!(search_ids(&result), (Vec::new(), vec![201], Vec::new()));
        let (_, result) = search(&router, "/api/v1/me/search?q=gamma", &env.alice_token).await;
        assert_eq!(search_ids(&result), (Vec::new(), Vec::new(), Vec::new()));

        // Dave has the movie cluster only: live and series answer empty.
        let (_, result) = search(&router, "/api/v1/me/search?q=alpha", &env.dave_token).await;
        assert_eq!(search_ids(&result), (Vec::new(), vec![201], Vec::new()));

        // Carol has no web player right.
        let (status, bytes) = request(&router, "GET", "/api/v1/me/search?q=alpha", &env.carol_token).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body, json!({ "error": "forbidden" }));

        // The query needs at least two trimmed characters.
        for uri in ["/api/v1/me/search", "/api/v1/me/search?q=", "/api/v1/me/search?q=a", "/api/v1/me/search?q=%20a%20"]
        {
            let (status, bytes) = request(&router, "GET", uri, &env.bob_token).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body, json!({ "error": "invalid_query" }), "{uri}");
        }
        let (status, _) = request(&router, "GET", "/api/v1/me/search?q=alpha&limit=abc", &env.bob_token).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, bytes) = request(&router, "HEAD", "/api/v1/me/search?q=alpha", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, Vec::<u8>::new());
    }

    #[tokio::test]
    async fn search_m3u_only_and_memory_cache() {
        let env = setup_search_env();
        seed_m3u_disk(
            &env,
            vec![
                m3u_live_item(501, "News", "Alpha M3U Live", 2, 5),
                m3u_movie_item(502, "Movies", "Alpha M3U Movie", 1),
                m3u_series_item(503, "Series", "Alpha M3U Show", 3),
            ],
        );

        let mut live_tree = BPlusTree::new();
        live_tree.insert(101, live_item(101, "News", "Alpha News", 1, 10, true));
        let mut vod_tree = BPlusTree::new();
        vod_tree.insert(201, movie_item(201, "Movies", "Alpha Movie", 1));
        let mut series_tree = BPlusTree::new();
        series_tree.insert(301, series_item(301, "Series", "Alpha Show", 1));
        env.app_state.playlists.data.write().await.insert(
            "main".to_string(),
            TargetPlaylistStorage {
                xtream: Some(PlaylistXtreamStorage::from_trees(live_tree, vod_tree, series_tree)),
                m3u: None,
                id_mapping: None,
            },
        );
        let router = search_router(&env);

        let (_, result) = search(&router, "/api/v1/me/search?q=alpha", &env.eve_token).await;
        assert_eq!(search_ids(&result), (vec![501], vec![502], vec![503]));
        let channel = &result.live[0];
        assert_eq!(channel.channel_no, 5);
        assert_eq!(channel.epg_channel_id.as_deref(), Some("501.example.com"));
        assert!(channel.has_catchup);
        assert_eq!(opened_picture(&env, channel.logo.as_deref().unwrap()), poster_url(501));
        assert_eq!(opened_picture(&env, result.movies[0].poster.as_deref().unwrap()), poster_url(502));

        let (_, result) = search(&router, "/api/v1/me/search?q=alpha", &env.bob_token).await;
        assert_eq!(search_ids(&result), (vec![101], vec![201], vec![301]));
        assert!(result.live[0].has_catchup);
    }

    #[tokio::test]
    async fn search_finds_only_titles_of_the_chosen_groups() {
        let env = setup_search_env();
        seed_all(&env);
        let router = search_router(&env);
        let hidden = shared::model::PlaylistBouquetDto {
            xtream: Some(shared::model::PlaylistClusterBouquetDto {
                live: Some(vec!["News".into()]),
                vod: Some(vec!["Docs".into()]),
                series: None,
            }),
            xtream_mode: shared::model::TargetBouquetMode::Blacklist,
            ..Default::default()
        };
        tuliprox_repository::save_user_bouquet(&env.app_state.app_config, "main", "bob", &hidden).await.unwrap();

        let (_, result) = search(&router, "/api/v1/me/search?q=alpha", &env.bob_token).await;
        assert_eq!(result.live.iter().filter(|channel| channel.group == "News").count(), 0);
        assert_eq!(search_ids(&result).1, vec![201]);
        let (_, result) = search(&router, "/api/v1/me/search?q=gamma", &env.bob_token).await;
        assert_eq!(search_ids(&result).1, Vec::<u32>::new());

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/groups", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let groups: Vec<shared::model::CatalogGroupDto> = serde_json::from_slice(&bytes).unwrap();
        assert!(!groups.is_empty() && groups.iter().all(|group| group.group != "Docs"), "{groups:?}");
        let (status, _) = request(&router, "GET", "/api/v1/me/catalog/movies/203", &env.bob_token).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/live/groups", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let groups: Vec<shared::model::UserLiveGroupDto> = serde_json::from_slice(&bytes).unwrap();
        assert!(groups.iter().all(|group| group.name != "News"), "{groups:?}");
        let (_, bytes) = request(&router, "GET", "/api/v1/me/live/channels?group=News", &env.bob_token).await;
        let page: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page["items"], json!([]));
    }

    #[tokio::test]
    async fn films_of_a_disabled_input_are_hidden() {
        let env = setup_search_env();
        seed_all(&env);
        let mut sources = env.app_state.app_config.sources.load().as_ref().clone();
        Arc::make_mut(&mut sources.inputs[0]).enabled = false;
        env.app_state.app_config.sources.store(Arc::new(sources));
        let (_, result) = search(&search_router(&env), "/api/v1/me/search?q=alpha", &env.bob_token).await;
        assert_eq!(search_ids(&result), (vec![104, 101], Vec::new(), vec![302]));
    }
}
