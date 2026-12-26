//! Web player live TV API under `/api/v1/me/live`:
//! - `GET /groups`: visible live channel groups in playlist order with visible channel counts
//! - `GET /channels`: paged visible live channels of one group, or of all groups, in playlist order
//! - `GET /guide`: the same channels with overlapping EPG programmes, optionally of a single channel

use crate::{
    api::{
        auth_middleware::ApiUserContext,
        endpoints::{
            me_catalog_api::{chosen_groups, target_skips_cluster},
            v1_api_playlist::{
                epg_inspect::query_channels_epg_programmes,
                inspect_common::CaseInsensitiveNeedle,
                items::{drain_records, is_live_record_visible, StoredPlaylistRecord},
            },
            xmltv_api::rewrite_epg_resource_icon,
        },
        model::AppState,
    },
    model::{ConfigTarget, ProxyUserCredentials},
    repository::{iter_raw_m3u_target_playlist, iter_raw_xtream_target_playlist, UserBouquetFilter},
};
use axum::{
    extract::{Query, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use shared::{
    error::TuliproxError,
    model::{
        archive_info, EpgProgramme, PlaylistItem, TargetType, UserLiveChannelDto, UserLiveErrorDto, UserLiveGroupDto,
        UserLiveGuideChannelDto, UserLiveGuideProgrammeDto, UserLivePageDto, XtreamCluster,
    },
    utils::concat_path_leading_slash,
};
use std::{
    collections::{HashMap, HashSet},
    ops::ControlFlow,
    sync::Arc,
};
use tuliprox_core::utils::epg_parser::{format_iso_time_with_timeshift, parse_timeshift, EpgTimeShift};

const DEFAULT_CHANNELS_LIMIT: usize = 100;
const MAX_CHANNELS_LIMIT: usize = 500;
const DEFAULT_GUIDE_LIMIT: usize = 50;
const MAX_GUIDE_LIMIT: usize = 200;
const DEFAULT_GUIDE_LOOKBACK_SECS: i64 = 2 * 3600;
const DEFAULT_GUIDE_WINDOW_SECS: i64 = 14 * 3600;
const MAX_GUIDE_WINDOW_SECS: i64 = 48 * 3600;

type Params = HashMap<String, String>;
type ApiErr = (StatusCode, &'static str);

/// Registers `/api/v1/me/live/*` routes for `me_player_api_register`.
pub(super) fn me_live_api_router() -> Router<Arc<AppState>> {
    Router::new().nest(
        "/live",
        Router::new()
            .route("/groups", get(get_me_live_groups))
            .route("/channels", get(get_me_live_channels))
            .route("/guide", get(get_me_live_guide)),
    )
}

fn error_response(status: StatusCode, code: &str) -> Response {
    let mut response = (status, Json(UserLiveErrorDto { error: code.to_string() })).into_response();
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    response
}

fn private_json_response<T: serde::Serialize>(value: &T) -> Response {
    let mut response = Json(value).into_response();
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    response
}

fn ensure_web_player_enabled(api_user: &ApiUserContext) -> Result<(), ApiErr> {
    if api_user.user.player_features.web_player {
        Ok(())
    } else {
        Err((StatusCode::FORBIDDEN, "feature_disabled"))
    }
}

/// The group to list: `None` for all groups, an error for a blank name.
fn parse_group(params: &Params) -> Result<Option<&str>, ApiErr> {
    let Some(group) = params.get("group") else {
        return Ok(None);
    };
    if group.trim().is_empty() {
        return Err((StatusCode::BAD_REQUEST, "invalid_group"));
    }
    Ok(Some(group.as_str()))
}

/// A blank search counts as no search.
fn parse_search(params: &Params) -> Option<CaseInsensitiveNeedle> {
    CaseInsensitiveNeedle::new(params.get("search").map(String::as_str))
}

fn parse_channel(params: &Params) -> Result<Option<u32>, ApiErr> {
    let Some(raw) = params.get("channel") else {
        return Ok(None);
    };
    let channel = raw.trim().parse::<u32>().map_err(|_| (StatusCode::BAD_REQUEST, "invalid_channel"))?;
    Ok(Some(channel))
}

fn parse_paging(params: &Params, default_limit: usize, max_limit: usize) -> Result<(usize, usize), ApiErr> {
    let offset = match params.get("offset") {
        Some(raw) => raw.trim().parse::<usize>().map_err(|_| (StatusCode::BAD_REQUEST, "invalid_offset"))?,
        None => 0,
    };
    let limit = match params.get("limit") {
        Some(raw) => {
            let parsed = raw.trim().parse::<usize>().map_err(|_| (StatusCode::BAD_REQUEST, "invalid_limit"))?;
            if parsed == 0 {
                return Err((StatusCode::BAD_REQUEST, "invalid_limit"));
            }
            parsed.min(max_limit)
        }
        None => default_limit,
    };
    Ok((offset, limit))
}

fn parse_unix_param(params: &Params, key: &str, err_code: &'static str) -> Result<Option<i64>, ApiErr> {
    let Some(raw) = params.get(key) else {
        return Ok(None);
    };
    let ts = raw.trim().parse::<i64>().map_err(|_| (StatusCode::BAD_REQUEST, err_code))?;
    if chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0).is_none() {
        return Err((StatusCode::BAD_REQUEST, err_code));
    }
    Ok(Some(ts))
}

fn parse_guide_window(params: &Params, now: i64) -> Result<(i64, i64), ApiErr> {
    let from_ts = parse_unix_param(params, "from", "invalid_from")?
        .unwrap_or_else(|| now.saturating_sub(DEFAULT_GUIDE_LOOKBACK_SECS));
    let to_ts = parse_unix_param(params, "to", "invalid_to")?
        .unwrap_or_else(|| from_ts.saturating_add(DEFAULT_GUIDE_WINDOW_SECS));
    if to_ts <= from_ts {
        return Err((StatusCode::BAD_REQUEST, "to_must_be_after_from"));
    }
    if to_ts.saturating_sub(from_ts) > MAX_GUIDE_WINDOW_SECS {
        return Err((StatusCode::BAD_REQUEST, "window_exceeds_48_hours"));
    }
    Ok((from_ts, to_ts))
}

trait LiveRecordVisitor {
    fn visit<R>(&mut self, record: &R) -> ControlFlow<()>
    where
        R: StoredPlaylistRecord,
        for<'a> PlaylistItem: From<&'a R>;
}

/// What the caller may see and wants to see.
struct LiveView<'a> {
    user: &'a ProxyUserCredentials,
    groups: Option<UserBouquetFilter>,
    target_skips: bool,
}

impl<'a> LiveView<'a> {
    async fn new(app_state: &AppState, api_user: &'a ApiUserContext) -> Self {
        Self {
            user: &api_user.user,
            groups: chosen_groups(app_state, api_user, XtreamCluster::Live).await,
            target_skips: target_skips_cluster(app_state, &api_user.target.name, XtreamCluster::Live),
        }
    }

    fn shows<R>(&self, record: &R) -> bool
    where
        R: StoredPlaylistRecord,
        for<'b> PlaylistItem: From<&'b R>,
    {
        !self.target_skips
            && self.groups.as_ref().is_none_or(|groups| groups.allows(record.group()))
            && is_live_record_visible(record, self.user)
    }
}

struct LiveGroupCollector<'a> {
    view: LiveView<'a>,
    groups: Vec<(Arc<str>, usize)>,
    index_by_name: HashMap<Arc<str>, usize>,
}

impl<'a> LiveGroupCollector<'a> {
    fn new(view: LiveView<'a>) -> Self { Self { view, groups: Vec::new(), index_by_name: HashMap::new() } }

    fn into_dtos(self) -> Vec<UserLiveGroupDto> {
        self.groups
            .into_iter()
            .map(|(name, channel_count)| UserLiveGroupDto { name: name.to_string(), channel_count })
            .collect()
    }
}

impl LiveRecordVisitor for LiveGroupCollector<'_> {
    fn visit<R>(&mut self, record: &R) -> ControlFlow<()>
    where
        R: StoredPlaylistRecord,
        for<'b> PlaylistItem: From<&'b R>,
    {
        if !self.view.shows(record) {
            return ControlFlow::Continue(());
        }
        let group_name = record.group();
        if group_name.trim().is_empty() {
            return ControlFlow::Continue(());
        }
        if let Some(&idx) = self.index_by_name.get(group_name) {
            self.groups[idx].1 += 1;
        } else {
            let key: Arc<str> = Arc::from(group_name);
            let idx = self.groups.len();
            self.index_by_name.insert(Arc::clone(&key), idx);
            self.groups.push((key, 1));
        }
        ControlFlow::Continue(())
    }
}

/// Which of the visible channels a page lists.
struct ChannelFilter<'a> {
    /// `None` lists the channels of all groups.
    group: Option<&'a str>,
    search: Option<CaseInsensitiveNeedle>,
    /// Virtual id of the one channel to list, when asked for.
    channel: Option<u32>,
}

impl ChannelFilter<'_> {
    fn accepts<R: StoredPlaylistRecord>(&self, record: &R) -> bool {
        // The group list leaves out channels without a group, so the list of all channels does it too.
        self.group.map_or_else(|| self.channel.is_some() || !record.group().trim().is_empty(), |g| record.group() == g)
            && self.channel.is_none_or(|channel| record.virtual_id() == channel)
            && self.search.as_ref().is_none_or(|search| search.is_in(record.name()))
    }
}

struct LiveChannelPageCollector<'a> {
    view: LiveView<'a>,
    filter: &'a ChannelFilter<'a>,
    offset: usize,
    limit: usize,
    seen: usize,
    items: Vec<UserLiveChannelDto>,
    has_more: bool,
    encrypt_secret: [u8; 16],
    resource_url: &'a str,
}

impl<'a> LiveChannelPageCollector<'a> {
    fn new(
        view: LiveView<'a>,
        filter: &'a ChannelFilter<'a>,
        offset: usize,
        limit: usize,
        encrypt_secret: [u8; 16],
        resource_url: &'a str,
    ) -> Self {
        Self {
            view,
            filter,
            offset,
            limit,
            seen: 0,
            items: Vec::with_capacity(limit.min(64)),
            has_more: false,
            encrypt_secret,
            resource_url,
        }
    }

    fn into_page(self) -> UserLivePageDto<UserLiveChannelDto> {
        let next_offset = if self.has_more { self.offset.checked_add(self.items.len()) } else { None };
        UserLivePageDto { items: self.items, next_offset }
    }
}

impl LiveRecordVisitor for LiveChannelPageCollector<'_> {
    fn visit<R>(&mut self, record: &R) -> ControlFlow<()>
    where
        R: StoredPlaylistRecord,
        for<'b> PlaylistItem: From<&'b R>,
    {
        if !self.filter.accepts(record) || !self.view.shows(record) {
            return ControlFlow::Continue(());
        }
        let index = self.seen;
        self.seen += 1;
        if index < self.offset {
            return ControlFlow::Continue(());
        }
        if self.items.len() >= self.limit {
            self.has_more = true;
            return ControlFlow::Break(());
        }
        let raw_logo = if record.logo().is_empty() { record.logo_small() } else { record.logo() };
        let logo = if raw_logo.is_empty() {
            String::new()
        } else {
            rewrite_epg_resource_icon(&self.encrypt_secret, self.resource_url, Some(Arc::from(raw_logo)))
                .map(|rewritten| rewritten.to_string())
                .unwrap_or_default()
        };
        let (has_catchup, catchup_days) =
            archive_info(record.additional_properties(), record.time_shift().unwrap_or_default());
        self.items.push(UserLiveChannelDto {
            virtual_id: record.virtual_id(),
            name: record.name().to_string(),
            channel_no: record.channel_no(),
            logo,
            group: record.group().to_string(),
            epg_channel_id: record.epg_channel_id().filter(|id| !id.is_empty()).map(str::to_string),
            has_catchup,
            catchup_days,
        });
        ControlFlow::Continue(())
    }
}

async fn scan_in_memory_live_records<V: LiveRecordVisitor>(
    app_state: &AppState,
    target: &ConfigTarget,
    visitor: &mut V,
) -> bool {
    let playlists = app_state.playlists.data.read().await;
    let Some(storage) = playlists.get(target.name.as_str()) else {
        return false;
    };
    if target.has_output(TargetType::Xtream) {
        if let Some(x_storage) = &storage.xtream {
            let (tree, order) = x_storage.get_cluster(XtreamCluster::Live);
            if order.is_empty() && !tree.is_empty() {
                for (_, record) in tree {
                    if visitor.visit(record).is_break() {
                        break;
                    }
                }
            } else {
                for (_, key) in order {
                    if let Some(record) = tree.query(key) {
                        if visitor.visit(record).is_break() {
                            break;
                        }
                    }
                }
            }
            return true;
        }
    }
    if target.has_output(TargetType::M3u) {
        if let Some(tree) = &storage.m3u {
            // The tree is sorted by id; the order of the playlist is the ordinal of the records.
            let mut order: Vec<(u32, u32)> = tree.iter().map(|(id, record)| (record.source_ordinal, *id)).collect();
            order.sort_unstable();
            for (_, id) in &order {
                if tree.query(id).is_some_and(|record| visitor.visit(record).is_break()) {
                    break;
                }
            }
            return true;
        }
    }
    false
}

async fn scan_target_live_records<V: LiveRecordVisitor>(
    app_state: &AppState,
    target: &ConfigTarget,
    visitor: &mut V,
) -> Result<(), TuliproxError> {
    if scan_in_memory_live_records(app_state, target, visitor).await {
        return Ok(());
    }
    if target.has_output(TargetType::Xtream) {
        if let Some(records) = iter_raw_xtream_target_playlist(&app_state.app_config, target, XtreamCluster::Live).await
        {
            drain_records(records, |record| visitor.visit(&record)).await?;
        }
    } else if target.has_output(TargetType::M3u) {
        if let Some(records) =
            iter_raw_m3u_target_playlist(&app_state.app_config, target, Some(XtreamCluster::Live)).await
        {
            drain_records(records, |record| visitor.visit(&record)).await?;
        }
    }
    Ok(())
}

async fn collect_live_channel_page(
    app_state: &AppState,
    api_user: &ApiUserContext,
    filter: &ChannelFilter<'_>,
    offset: usize,
    limit: usize,
) -> Result<UserLivePageDto<UserLiveChannelDto>, ApiErr> {
    if !api_user.user.allows_cluster(XtreamCluster::Live) {
        return Ok(UserLivePageDto { items: Vec::new(), next_offset: None });
    }
    let resource_url = {
        let config = app_state.app_config.config.load();
        let web_ui_path = config.web_ui.as_ref().and_then(|web_ui| web_ui.path.as_ref()).map_or("", String::as_str);
        concat_path_leading_slash(web_ui_path, "api/v1/playlist/resource")
    };
    let encrypt_secret = app_state.get_encrypt_secret();
    let mut collector = LiveChannelPageCollector::new(
        LiveView::new(app_state, api_user).await,
        filter,
        offset,
        limit,
        encrypt_secret,
        &resource_url,
    );
    scan_target_live_records(app_state, &api_user.target, &mut collector)
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "failed_reading_channels"))?;
    Ok(collector.into_page())
}

/// `described` adds the descriptions, which would blow up a page of many channels.
fn to_guide_programmes(
    programmes: Vec<EpgProgramme>,
    timeshift: &EpgTimeShift,
    described: bool,
) -> Vec<UserLiveGuideProgrammeDto> {
    programmes
        .into_iter()
        .map(|programme| UserLiveGuideProgrammeDto {
            start: format_iso_time_with_timeshift(programme.start, timeshift),
            start_ts: programme.start,
            stop: format_iso_time_with_timeshift(programme.stop, timeshift),
            stop_ts: programme.stop,
            title: programme.title.as_deref().unwrap_or_default().to_string(),
            description: programme.desc.as_deref().filter(|_| described).unwrap_or_default().to_string(),
        })
        .collect()
}

fn unique_epg_ids(channels: &[UserLiveChannelDto]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for channel in channels {
        if let Some(epg_id) = channel.epg_channel_id.as_deref().map(str::trim).filter(|id| !id.is_empty()) {
            if seen.insert(epg_id) {
                ids.push(epg_id.to_string());
            }
        }
    }
    ids
}

/// Lists live channel groups of the caller's target in playlist order with visible channel counts.
pub async fn get_me_live_groups(State(app_state): State<Arc<AppState>>, api_user: ApiUserContext) -> Response {
    if let Err((status, code)) = ensure_web_player_enabled(&api_user) {
        return error_response(status, code);
    }
    if !api_user.user.allows_cluster(XtreamCluster::Live) {
        return private_json_response(&Vec::<UserLiveGroupDto>::new());
    }
    let mut collector = LiveGroupCollector::new(LiveView::new(&app_state, &api_user).await);
    if scan_target_live_records(&app_state, &api_user.target, &mut collector).await.is_err() {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed_reading_channels");
    }
    private_json_response(&collector.into_dtos())
}

/// Lists paged visible live channels in playlist order: of one group, or of all groups without `group`.
pub async fn get_me_live_channels(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Query(params): Query<Params>,
) -> Response {
    if let Err((status, code)) = ensure_web_player_enabled(&api_user) {
        return error_response(status, code);
    }
    let group = match parse_group(&params) {
        Ok(group) => group,
        Err((status, code)) => return error_response(status, code),
    };
    let (offset, limit) = match parse_paging(&params, DEFAULT_CHANNELS_LIMIT, MAX_CHANNELS_LIMIT) {
        Ok(paging) => paging,
        Err((status, code)) => return error_response(status, code),
    };
    let filter = ChannelFilter { group, search: parse_search(&params), channel: None };
    match collect_live_channel_page(&app_state, &api_user, &filter, offset, limit).await {
        Ok(page) => private_json_response(&page),
        Err((status, code)) => error_response(status, code),
    }
}

/// Lists paged visible live channels with overlapping EPG programmes: of one group, of all groups
/// without `group`, or of the one channel given by `channel`.
pub async fn get_me_live_guide(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Query(params): Query<Params>,
) -> Response {
    if let Err((status, code)) = ensure_web_player_enabled(&api_user) {
        return error_response(status, code);
    }
    let group = match parse_group(&params) {
        Ok(group) => group,
        Err((status, code)) => return error_response(status, code),
    };
    let channel = match parse_channel(&params) {
        Ok(channel) => channel,
        Err((status, code)) => return error_response(status, code),
    };
    let (offset, limit) = match parse_paging(&params, DEFAULT_GUIDE_LIMIT, MAX_GUIDE_LIMIT) {
        Ok(paging) => paging,
        Err((status, code)) => return error_response(status, code),
    };
    let now = chrono::Utc::now().timestamp();
    let (from_ts, to_ts) = match parse_guide_window(&params, now) {
        Ok(window) => window,
        Err((status, code)) => return error_response(status, code),
    };
    let filter = ChannelFilter { group, search: parse_search(&params), channel };
    let page = match collect_live_channel_page(&app_state, &api_user, &filter, offset, limit).await {
        Ok(page) => page,
        Err((status, code)) => return error_response(status, code),
    };
    if page.items.is_empty() {
        return private_json_response(&UserLivePageDto::<UserLiveGuideChannelDto> {
            items: Vec::new(),
            next_offset: None,
        });
    }

    let channel_ids = unique_epg_ids(&page.items);
    let timeshift = parse_timeshift(api_user.user.epg_timeshift.as_deref());
    let mut guide_by_id: HashMap<String, Vec<UserLiveGuideProgrammeDto>> = HashMap::new();
    if !channel_ids.is_empty() {
        let rows = match query_channels_epg_programmes(&app_state, &api_user.target, &channel_ids, from_ts, to_ts).await
        {
            Ok(Some(rows)) => rows,
            Ok(None) => Vec::new(),
            Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed_reading_epg"),
        };
        for (id, programmes) in channel_ids.into_iter().zip(rows) {
            guide_by_id.insert(id, to_guide_programmes(programmes, &timeshift, channel.is_some()));
        }
    }

    let items = page
        .items
        .into_iter()
        .map(|channel| {
            let programmes = channel
                .epg_channel_id
                .as_deref()
                .map(str::trim)
                .and_then(|id| guide_by_id.get(id))
                .cloned()
                .unwrap_or_default();
            UserLiveGuideChannelDto::from_channel(channel, programmes)
        })
        .collect();
    private_json_response(&UserLivePageDto { items, next_offset: page.next_offset })
}

#[cfg(test)]
#[allow(clippy::too_many_lines, clippy::similar_names)]
mod tests {
    use super::*;
    use crate::{
        api::{
            endpoints::{me_player_api::me_player_api_register, v1_api::v1_api_register},
            model::{create_test_app_state, AppState},
        },
        auth::create_jwt_api_user,
        model::{
            ApiProxyConfig, Config, ConfigSource, ConfigTarget, M3uTargetOutput, SourcesConfig, TargetOutput,
            XtreamTargetOutput,
        },
    };
    use axum::{
        body::{to_bytes, Body},
        http::{Method, Request, StatusCode},
    };
    use shared::{
        model::{
            ApiProxyConfigDto, CatchupProperties, ClusterFlags, EpgChannel, EpgProgramme, LiveStreamProperties,
            M3uPlaylistItem, M3uTargetOutputDto, PlayerFeaturesDto, PlaylistItemType, ProxyUserCredentialsDto,
            StreamProperties, TargetUserDto, UserId, VirtualId, WebAuthConfigDto, WebUiConfigDto, XtreamCluster,
            XtreamPlaylistItem, XtreamTargetOutputDto,
        },
        utils::Internable,
    };
    use std::{net::SocketAddr, path::Path, sync::Arc};
    use tempfile::TempDir;
    use tower::ServiceExt;
    use tuliprox_repository::{
        get_target_storage_path, m3u_get_epg_file_path_for_target, m3u_get_file_path_for_db,
        playlist_cache_loader::load_target_into_memory_cache, xtream_get_epg_file_path_for_target,
        xtream_get_file_path, xtream_get_storage_path, BPlusTree,
    };

    struct LiveTestEnv {
        _dir: TempDir,
        app_state: Arc<AppState>,
        web_auth: crate::model::WebAuthConfig,
    }

    fn make_target(name: &str, id: u16, outputs: Vec<TargetOutput>, use_memory_cache: bool) -> Arc<ConfigTarget> {
        Arc::new(ConfigTarget {
            managed_channels: Vec::new(),
            curation: None,
            id,
            enabled: true,
            name: name.to_string(),
            options: None,
            sort: None,
            filter: tuliprox_core::model::StagedFilter::default(),
            output: outputs,
            rename: None,
            mapping_ids: None,
            mapping: Arc::default(),
            favourites: None,
            processing_order: shared::model::ProcessingOrder::default(),
            execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache,
        })
    }

    fn setup_env(targets: Vec<Arc<ConfigTarget>>, users: Vec<TargetUserDto>) -> LiveTestEnv {
        let dir = TempDir::new().unwrap();
        let web_auth_dto = WebAuthConfigDto {
            enabled: true,
            issuer: "test".to_string(),
            secret: "test-secret".to_string(),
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
            web_ui: Some((&web_ui_dto).into()),
            ..Default::default()
        };
        let app_state = create_test_app_state(config);
        let sources = SourcesConfig {
            inputs: Vec::new(),
            sources: vec![ConfigSource { inputs: Vec::new(), targets }],
            ..Default::default()
        };
        app_state.app_config.sources.store(Arc::new(sources));

        let mut api_proxy = ApiProxyConfig::from(&ApiProxyConfigDto { user: users, ..Default::default() });
        for target_user in &mut api_proxy.user {
            for cred in &mut target_user.credentials {
                Arc::make_mut(cred).resolve_plan(&HashMap::new());
            }
        }
        app_state.app_config.set_api_proxy(api_proxy).unwrap();
        let web_auth = app_state.app_config.config.load().web_ui.as_ref().unwrap().auth.as_ref().unwrap().clone();
        LiveTestEnv { _dir: dir, app_state, web_auth }
    }

    fn user_dto(
        username: &str,
        web_player: bool,
        filter: Option<&str>,
        clusters: Option<ClusterFlags>,
        epg_timeshift: Option<&str>,
    ) -> ProxyUserCredentialsDto {
        ProxyUserCredentialsDto {
            username: username.to_string(),
            password: "pass".to_string(),
            ui_enabled: true,
            max_connections: 2,
            filter: filter.map(str::to_string),
            output_clusters: clusters,
            epg_timeshift: epg_timeshift.map(str::to_string),
            player_features: Some(PlayerFeaturesDto { web_player: Some(web_player), ..Default::default() }),
            ..Default::default()
        }
    }

    fn xtream_output() -> TargetOutput {
        TargetOutput::Xtream(XtreamTargetOutput::from(&XtreamTargetOutputDto::default()))
    }

    fn m3u_output() -> TargetOutput { TargetOutput::M3u(M3uTargetOutput::from(&M3uTargetOutputDto::default())) }

    #[allow(clippy::too_many_arguments)]
    fn xtream_live_item(
        virtual_id: u32,
        source_ordinal: u32,
        group: &str,
        name: &str,
        channel_no: u32,
        logo: &str,
        epg_id: Option<&str>,
        has_catchup: bool,
    ) -> XtreamPlaylistItem {
        XtreamPlaylistItem {
            virtual_id: VirtualId::new(virtual_id),
            provider_id: virtual_id,
            name: name.intern(),
            logo: logo.intern(),
            logo_small: "".intern(),
            group: group.intern(),
            title: name.intern(),
            parent_code: "".intern(),
            rec: "".intern(),
            url: format!("http://provider/{virtual_id}.ts").intern(),
            epg_channel_id: epg_id.map(Internable::intern),
            xtream_cluster: XtreamCluster::Live,
            additional_properties: has_catchup.then(|| {
                StreamProperties::Live(Box::new(LiveStreamProperties {
                    tv_archive: Some(1),
                    tv_archive_duration: Some(3),
                    ..Default::default()
                }))
            }),
            item_type: PlaylistItemType::Live,
            category_id: 1,
            input_name: "in1".intern(),
            channel_no,
            source_ordinal,
            input_stream_id: virtual_id.to_string().intern(),
            upstream_user_agent: None,
            input_url: "".intern(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn m3u_live_item(
        virtual_id: u32,
        source_ordinal: u32,
        group: &str,
        name: &str,
        chno: u32,
        logo: &str,
        epg_id: Option<&str>,
        has_catchup: bool,
    ) -> M3uPlaylistItem {
        M3uPlaylistItem {
            virtual_id: VirtualId::new(virtual_id),
            provider_id: virtual_id.to_string().intern(),
            name: name.intern(),
            chno,
            logo: logo.intern(),
            logo_small: "".intern(),
            group: group.intern(),
            title: name.intern(),
            parent_code: "".intern(),
            audio_track: "".intern(),
            time_shift: "".intern(),
            rec: "".intern(),
            url: format!("http://provider/{virtual_id}.ts").intern(),
            epg_channel_id: epg_id.map(Internable::intern),
            input_name: "in1".intern(),
            item_type: PlaylistItemType::Live,
            t_stream_url: "".intern(),
            t_resource_url: None,
            t_catchup_source: None,
            t_catchup_mode: None,
            source_ordinal,
            additional_properties: has_catchup.then(|| {
                StreamProperties::Live(Box::new(LiveStreamProperties {
                    catchup: Some(CatchupProperties { days: Some("5".intern()), ..Default::default() }),
                    ..Default::default()
                }))
            }),
            input_stream_id: virtual_id.to_string().intern(),
            upstream_user_agent: None,
            input_url: "".intern(),
        }
    }

    fn store_xtream_live(config: &Config, target: &str, items: Vec<XtreamPlaylistItem>) {
        let storage = xtream_get_storage_path(config, target).unwrap();
        let path = xtream_get_file_path(&storage, XtreamCluster::Live);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut tree = BPlusTree::new();
        for item in items {
            tree.insert(item.virtual_id.get(), item);
        }
        tree.store_with_index(&path, |item| item.source_ordinal).unwrap();
    }

    fn store_m3u(config: &Config, target: &str, items: Vec<M3uPlaylistItem>) {
        let target_path = get_target_storage_path(config, target).unwrap();
        let path = m3u_get_file_path_for_db(&target_path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut tree = BPlusTree::new();
        for item in items {
            tree.insert(item.virtual_id.get(), item);
        }
        tree.store_with_index(&path, |item| item.source_ordinal).unwrap();
    }

    fn store_epg(path: &Path, channels: &[EpgChannel]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut tree = BPlusTree::<Arc<str>, EpgChannel>::new();
        for ch in channels {
            tree.insert(Arc::clone(&ch.id), ch.clone());
        }
        tree.store(path).unwrap();
    }

    fn router(app_state: &Arc<AppState>) -> Router {
        me_player_api_register("")
            .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
            .with_state(Arc::clone(app_state))
    }

    async fn call(app: &Router, method: Method, uri: &str, token: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let body = to_bytes(res.into_body(), 1024 * 1024).await.unwrap().to_vec();
        (status, headers, body)
    }

    use axum::http::HeaderMap;

    #[tokio::test]
    async fn no_channel_shows_when_every_input_skips_live() {
        let target = make_target("main", 1, vec![xtream_output()], false);
        let users = vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![user_dto("alice", true, None, None, None)],
        }];
        let env = setup_env(vec![Arc::clone(&target)], users);
        let cfg = env.app_state.app_config.config.load_full();
        store_xtream_live(&cfg, "main", vec![xtream_live_item(10, 1, "News", "News 1", 1, "", None, false)]);
        let app = router(&env.app_state);
        let token = create_jwt_api_user(&env.web_auth, "alice", UserId::api("alice")).unwrap();

        for (skip_live, expected) in [(false, 1), (true, 0)] {
            let input = tuliprox_core::model::ConfigInput {
                id: 1,
                name: "in1".intern(),
                enabled: true,
                options: Some(tuliprox_core::model::ConfigInputOptions::from(&shared::model::ConfigInputOptionsDto {
                    skip_live,
                    ..Default::default()
                })),
                ..Default::default()
            };
            env.app_state.app_config.sources.store(Arc::new(SourcesConfig {
                inputs: vec![Arc::new(input)],
                sources: vec![ConfigSource { inputs: vec!["in1".intern()], targets: vec![Arc::clone(&target)] }],
                ..Default::default()
            }));
            let (status, _, body) = call(&app, Method::GET, "/api/v1/me/live/groups", &token).await;
            assert_eq!(status, StatusCode::OK);
            let groups: Vec<UserLiveGroupDto> = serde_json::from_slice(&body).unwrap();
            assert_eq!(groups.len(), expected, "skip_live {skip_live}");
        }
    }

    #[tokio::test]
    async fn blank_group_names_are_not_listed() {
        let target = make_target("main", 1, vec![xtream_output()], false);
        let users = vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![user_dto("alice", true, None, None, None)],
        }];
        let env = setup_env(vec![target], users);
        let cfg = env.app_state.app_config.config.load_full();
        store_xtream_live(
            &cfg,
            "main",
            vec![
                xtream_live_item(11, 1, "", "Blank 1", 1, "", None, false),
                xtream_live_item(10, 2, "News", "News 1", 2, "", None, false),
                xtream_live_item(12, 3, "   ", "Blank 2", 3, "", None, false),
            ],
        );
        let app = router(&env.app_state);
        let token = create_jwt_api_user(&env.web_auth, "alice", UserId::api("alice")).unwrap();

        let (status, _, body) = call(&app, Method::GET, "/api/v1/me/live/groups", &token).await;
        assert_eq!(status, StatusCode::OK);
        let groups: Vec<UserLiveGroupDto> = serde_json::from_slice(&body).unwrap();
        assert_eq!(groups, vec![UserLiveGroupDto { name: "News".to_string(), channel_count: 1 }]);

        let (status, _, body) = call(&app, Method::GET, "/api/v1/me/live/channels?group=%20%20", &token).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["error"], "invalid_group");
    }

    #[tokio::test]
    async fn xtream_groups_order_filter_counts_and_paging() {
        let target = make_target("main", 1, vec![xtream_output()], false);
        let users = vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![
                user_dto("alice", true, Some(r#"Group != "Hidden""#), None, None),
                user_dto("all_user", true, None, None, None),
            ],
        }];
        let env = setup_env(vec![target], users);
        let cfg = env.app_state.app_config.config.load_full();

        // Out-of-vid order via source_ordinal: Sports(30, ord 1), News(10, ord 2), Hidden(40, ord 3),
        // News(20, ord 4), News(50, ord 5), News(60, ord 6), VOD item in live tree(70, ord 7).
        let mut vod_like = xtream_live_item(70, 7, "News", "NotLive", 7, "", None, false);
        vod_like.item_type = PlaylistItemType::Video;
        vod_like.xtream_cluster = XtreamCluster::Video;

        store_xtream_live(
            &cfg,
            "main",
            vec![
                xtream_live_item(10, 2, "News", "News 1", 101, "http://cdn.example/n1.png", Some("n1.epg"), true),
                xtream_live_item(20, 4, "News", "News 2", 102, "", Some("n2.epg"), false),
                xtream_live_item(30, 1, "Sports", "Sports 1", 201, "http://cdn.example/s1.png", None, false),
                xtream_live_item(40, 3, "Hidden", "Hidden 1", 301, "", None, false),
                xtream_live_item(50, 5, "News", "News 3", 103, "", None, true),
                xtream_live_item(60, 6, "News", "News 4", 104, "", None, false),
                vod_like,
            ],
        );

        let app = router(&env.app_state);
        let alice_token = create_jwt_api_user(&env.web_auth, "alice", UserId::api("alice")).unwrap();

        // 1. Groups in playlist order, Hidden omitted, VOD omitted
        let (status, headers, body) = call(&app, Method::GET, "/api/v1/me/live/groups", &alice_token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "private, no-store");
        let groups: Vec<UserLiveGroupDto> = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            groups,
            vec![
                UserLiveGroupDto { name: "Sports".to_string(), channel_count: 1 },
                UserLiveGroupDto { name: "News".to_string(), channel_count: 4 },
            ]
        );

        // HEAD on /groups, /channels, /guide returns 200 with empty body
        for head_uri in
            ["/api/v1/me/live/groups", "/api/v1/me/live/channels?group=News", "/api/v1/me/live/guide?group=News"]
        {
            let (head_status, _, head_body) = call(&app, Method::HEAD, head_uri, &alice_token).await;
            assert_eq!(head_status, StatusCode::OK, "{head_uri}");
            assert_eq!(head_body, Vec::<u8>::new(), "{head_uri}");
        }

        // 2. Paging News with limit=2 through to the end without gaps or doubles
        let (s1, _, b1) =
            call(&app, Method::GET, "/api/v1/me/live/channels?group=News&offset=0&limit=2", &alice_token).await;
        assert_eq!(s1, StatusCode::OK);
        let p1: UserLivePageDto<UserLiveChannelDto> = serde_json::from_slice(&b1).unwrap();
        assert_eq!(p1.items.iter().map(|c| c.virtual_id).collect::<Vec<_>>(), vec![10, 20]);
        assert_eq!(p1.next_offset, Some(2));
        assert_eq!(p1.items[0].channel_no, 101);
        assert!(p1.items[0].has_catchup);
        assert!(!p1.items[1].has_catchup);
        assert!(p1.items[0].logo.starts_with("/api/v1/playlist/resource/"), "logo={}", p1.items[0].logo);
        assert!(!p1.items[0].logo.contains("cdn.example"));
        assert_eq!(p1.items[1].logo, "");

        let (s2, _, b2) =
            call(&app, Method::GET, "/api/v1/me/live/channels?group=News&offset=2&limit=2", &alice_token).await;
        assert_eq!(s2, StatusCode::OK);
        let p2: UserLivePageDto<UserLiveChannelDto> = serde_json::from_slice(&b2).unwrap();
        assert_eq!(p2.items.iter().map(|c| c.virtual_id).collect::<Vec<_>>(), vec![50, 60]);
        assert_eq!(p2.next_offset, None);
        let raw_p2: serde_json::Value = serde_json::from_slice(&b2).unwrap();
        assert!(raw_p2.get("next_offset").is_some_and(serde_json::Value::is_null));

        // Offset past end returns empty page with next_offset null
        let (s3, _, b3) =
            call(&app, Method::GET, "/api/v1/me/live/channels?group=News&offset=10&limit=2", &alice_token).await;
        assert_eq!(s3, StatusCode::OK);
        let p3: UserLivePageDto<UserLiveChannelDto> = serde_json::from_slice(&b3).unwrap();
        assert_eq!(p3.items, Vec::new());
        assert_eq!(p3.next_offset, None);

        // 3. Hidden group vs nonexistent group give identical response
        let (sh, _, bh) = call(&app, Method::GET, "/api/v1/me/live/channels?group=Hidden", &alice_token).await;
        let (sn, _, bn) = call(&app, Method::GET, "/api/v1/me/live/channels?group=DoesNotExist", &alice_token).await;
        assert_eq!(sh, StatusCode::OK);
        assert_eq!(sn, StatusCode::OK);
        assert_eq!(bh, bn);
        let empty: UserLivePageDto<UserLiveChannelDto> = serde_json::from_slice(&bh).unwrap();
        assert_eq!(empty.items, Vec::new());
        assert_eq!(empty.next_offset, None);

        // 4. Logo resource token resolves via public playlist_resource route without web UI permission
        let sealed = p1.items[0].logo.trim_start_matches("/api/v1/playlist/resource/");
        assert_ne!(sealed, "");
        let public_app = v1_api_register(true, &env.app_state, "")
            .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
            .with_state(Arc::clone(&env.app_state));
        let res_req = Request::builder().method("GET").uri(&p1.items[0].logo).body(Body::empty()).unwrap();
        let res_out = public_app.oneshot(res_req).await.unwrap();
        assert_ne!(res_out.status(), StatusCode::FORBIDDEN);
        assert_ne!(res_out.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn m3u_only_target_and_memory_cache_preserve_order_and_fields() {
        let disk_target = make_target("m3u_disk", 1, vec![m3u_output()], false);
        let mem_target = make_target("xtream_mem", 2, vec![xtream_output()], true);
        let m3u_mem_target = make_target("m3u_mem", 3, vec![m3u_output()], true);
        let users = vec![
            TargetUserDto {
                target: "m3u_disk".to_string(),
                credentials: vec![user_dto("u_disk", true, None, None, None)],
            },
            TargetUserDto {
                target: "xtream_mem".to_string(),
                credentials: vec![user_dto("u_xmem", true, None, None, None)],
            },
            TargetUserDto {
                target: "m3u_mem".to_string(),
                credentials: vec![user_dto("u_mmem", true, None, None, None)],
            },
        ];
        let env = setup_env(vec![disk_target.clone(), mem_target.clone(), m3u_mem_target.clone()], users);
        let cfg = env.app_state.app_config.config.load_full();

        store_m3u(
            &cfg,
            "m3u_disk",
            vec![
                m3u_live_item(200, 1, "Doc", "Doc First", 11, "", Some("doc1"), true),
                m3u_live_item(100, 2, "Doc", "Doc Second", 12, "", None, false),
            ],
        );
        store_xtream_live(
            &cfg,
            "xtream_mem",
            vec![
                xtream_live_item(20, 2, "Kids", "Kids 2", 2, "", None, false),
                xtream_live_item(10, 1, "Kids", "Kids 1", 1, "", None, true),
            ],
        );
        store_m3u(
            &cfg,
            "m3u_mem",
            vec![
                m3u_live_item(8, 1, "Music", "MTV 1", 5, "", None, false),
                m3u_live_item(3, 2, "Music", "MTV 2", 6, "", None, true),
            ],
        );

        load_target_into_memory_cache(&env.app_state.app_config, &env.app_state.playlists, &mem_target).await;
        load_target_into_memory_cache(&env.app_state.app_config, &env.app_state.playlists, &m3u_mem_target).await;

        let app = router(&env.app_state);

        // M3U-only disk target keeps source_ordinal order (200 before 100)
        let t_disk = create_jwt_api_user(&env.web_auth, "u_disk", UserId::api("u_disk")).unwrap();
        let (s, _, b) = call(&app, Method::GET, "/api/v1/me/live/channels?group=Doc", &t_disk).await;
        assert_eq!(s, StatusCode::OK);
        let p: UserLivePageDto<UserLiveChannelDto> = serde_json::from_slice(&b).unwrap();
        assert_eq!(p.items.iter().map(|c| c.virtual_id).collect::<Vec<_>>(), vec![200, 100]);
        assert!(p.items[0].has_catchup);
        assert!(!p.items[1].has_catchup);

        // Xtream memory-cache target keeps source_ordinal order (10 before 20)
        let t_xmem = create_jwt_api_user(&env.web_auth, "u_xmem", UserId::api("u_xmem")).unwrap();
        let (s, _, b) = call(&app, Method::GET, "/api/v1/me/live/channels?group=Kids", &t_xmem).await;
        assert_eq!(s, StatusCode::OK);
        let p: UserLivePageDto<UserLiveChannelDto> = serde_json::from_slice(&b).unwrap();
        assert_eq!(p.items.iter().map(|c| c.virtual_id).collect::<Vec<_>>(), vec![10, 20]);

        // M3U memory-cache target keeps source_ordinal order too (8 before 3)
        let t_mmem = create_jwt_api_user(&env.web_auth, "u_mmem", UserId::api("u_mmem")).unwrap();
        let (s, _, b) = call(&app, Method::GET, "/api/v1/me/live/groups", &t_mmem).await;
        assert_eq!(s, StatusCode::OK);
        let groups: Vec<UserLiveGroupDto> = serde_json::from_slice(&b).unwrap();
        assert_eq!(groups, vec![UserLiveGroupDto { name: "Music".to_string(), channel_count: 2 }]);
        let (s, _, b) = call(&app, Method::GET, "/api/v1/me/live/channels?group=Music", &t_mmem).await;
        assert_eq!(s, StatusCode::OK);
        let p: UserLivePageDto<UserLiveChannelDto> = serde_json::from_slice(&b).unwrap();
        assert_eq!(p.items.iter().map(|c| c.virtual_id).collect::<Vec<_>>(), vec![8, 3]);
    }

    #[tokio::test]
    async fn guide_overlap_timeshift_paging_and_empty_guides() {
        let target = make_target("main", 1, vec![xtream_output()], false);
        let users = vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![user_dto("alice", true, None, None, Some("+02:00"))],
        }];
        let env = setup_env(vec![target], users);
        let cfg = env.app_state.app_config.config.load_full();

        store_xtream_live(
            &cfg,
            "main",
            vec![
                xtream_live_item(1, 1, "News", "Ch1", 1, "", Some("ch1.epg"), false),
                xtream_live_item(2, 2, "News", "Ch2 NoEPG", 2, "", None, false),
                xtream_live_item(3, 3, "News", "Ch3 MissingEPG", 3, "", Some("missing.epg"), false),
            ],
        );

        let epg_path = xtream_get_epg_file_path_for_target(&xtream_get_storage_path(&cfg, "main").unwrap());
        let mut before = EpgProgramme::new(1_700_000_000, 1_700_003_600, "ch1.epg".intern());
        before.title = Some("Before Window".intern());
        let mut overlap_start = EpgProgramme::new(1_700_003_000, 1_700_005_000, "ch1.epg".intern());
        overlap_start.title = Some("Overlap Start".intern());
        let mut inside = EpgProgramme::new(1_700_005_000, 1_700_007_000, "ch1.epg".intern());
        inside.title = Some("Inside Window".intern());
        let mut after = EpgProgramme::new(1_700_010_000, 1_700_012_000, "ch1.epg".intern());
        after.title = Some("After Window".intern());

        store_epg(
            &epg_path,
            &[EpgChannel {
                id: "ch1.epg".intern(),
                title: Some("Channel 1".intern()),
                icon: None,
                programmes: vec![before, overlap_start, inside, after],
            }],
        );

        let app = router(&env.app_state);
        let token = create_jwt_api_user(&env.web_auth, "alice", UserId::api("alice")).unwrap();

        // Window [1700003600, 1700010000) excludes `before` (stop == from) and `after` (start == to)
        let (s1, _, b1) = call(
            &app,
            Method::GET,
            "/api/v1/me/live/guide?group=News&from=1700003600&to=1700010000&offset=0&limit=2",
            &token,
        )
        .await;
        assert_eq!(s1, StatusCode::OK);
        let p1: UserLivePageDto<UserLiveGuideChannelDto> = serde_json::from_slice(&b1).unwrap();
        assert_eq!(p1.next_offset, Some(2));
        assert_eq!(p1.items.len(), 2);
        assert_eq!(p1.items[0].virtual_id, 1);
        assert_eq!(
            p1.items[0].programmes.iter().map(|p| p.title.as_str()).collect::<Vec<_>>(),
            vec!["Overlap Start", "Inside Window"]
        );
        assert!(p1.items[0].programmes[0].start.ends_with("+02:00"));
        assert!(p1.items[0].programmes[0].stop.ends_with("+02:00"));
        assert_eq!(p1.items[0].programmes[0].start_ts, 1_700_003_000);
        assert_eq!(p1.items[1].virtual_id, 2);
        assert_eq!(p1.items[1].programmes, Vec::new());

        let (s2, _, b2) = call(
            &app,
            Method::GET,
            "/api/v1/me/live/guide?group=News&from=1700003600&to=1700010000&offset=2&limit=2",
            &token,
        )
        .await;
        assert_eq!(s2, StatusCode::OK);
        let p2: UserLivePageDto<UserLiveGuideChannelDto> = serde_json::from_slice(&b2).unwrap();
        assert_eq!(p2.next_offset, None);
        assert_eq!(p2.items.len(), 1);
        assert_eq!(p2.items[0].virtual_id, 3);
        assert_eq!(p2.items[0].programmes, Vec::new());
    }

    #[tokio::test]
    async fn auth_rights_and_parameter_validation() {
        let target = make_target("main", 1, vec![m3u_output()], false);
        let vod_only = ClusterFlags::Vod;
        let users = vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![
                user_dto("no_web", false, None, None, None),
                user_dto("no_live", true, None, Some(vod_only), None),
                user_dto("ok", true, None, None, None),
            ],
        }];
        let env = setup_env(vec![target], users);
        let cfg = env.app_state.app_config.config.load_full();
        store_m3u(&cfg, "main", vec![m3u_live_item(1, 1, "News", "CNN", 1, "", None, false)]);

        let app = router(&env.app_state);
        let no_web = create_jwt_api_user(&env.web_auth, "no_web", UserId::api("no_web")).unwrap();
        let no_live = create_jwt_api_user(&env.web_auth, "no_live", UserId::api("no_live")).unwrap();
        let ok = create_jwt_api_user(&env.web_auth, "ok", UserId::api("ok")).unwrap();

        // Missing web_player right -> 403 JSON on all 3 routes
        for uri in ["/api/v1/me/live/groups", "/api/v1/me/live/channels?group=News", "/api/v1/me/live/guide?group=News"]
        {
            let (status, _, body) = call(&app, Method::GET, uri, &no_web).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            let err: UserLiveErrorDto = serde_json::from_slice(&body).unwrap();
            assert_eq!(err.error, "feature_disabled");
        }

        // Missing Live cluster right -> empty 200 (reveals no group names or counts)
        let (sg, _, bg) = call(&app, Method::GET, "/api/v1/me/live/groups", &no_live).await;
        assert_eq!(sg, StatusCode::OK);
        assert_eq!(serde_json::from_slice::<Vec<UserLiveGroupDto>>(&bg).unwrap(), Vec::new());

        let (sc, _, bc) = call(&app, Method::GET, "/api/v1/me/live/channels?group=News", &no_live).await;
        assert_eq!(sc, StatusCode::OK);
        let pc: UserLivePageDto<UserLiveChannelDto> = serde_json::from_slice(&bc).unwrap();
        assert_eq!(pc, UserLivePageDto { items: Vec::new(), next_offset: None });

        let (sgu, _, bgu) = call(&app, Method::GET, "/api/v1/me/live/guide?group=News", &no_live).await;
        assert_eq!(sgu, StatusCode::OK);
        let pgu: UserLivePageDto<UserLiveGuideChannelDto> = serde_json::from_slice(&bgu).unwrap();
        assert_eq!(pgu, UserLivePageDto { items: Vec::new(), next_offset: None });

        // Invalid parameters -> 400 JSON before reading
        for (uri, expected_code) in [
            ("/api/v1/me/live/channels?group=%20%20", "invalid_group"),
            ("/api/v1/me/live/channels?group=News&offset=abc", "invalid_offset"),
            ("/api/v1/me/live/channels?group=News&offset=-1", "invalid_offset"),
            ("/api/v1/me/live/channels?group=News&limit=0", "invalid_limit"),
            ("/api/v1/me/live/channels?group=News&limit=xyz", "invalid_limit"),
            ("/api/v1/me/live/guide?group=News&limit=0", "invalid_limit"),
            ("/api/v1/me/live/guide?group=News&from=bad", "invalid_from"),
            ("/api/v1/me/live/guide?group=News&to=bad", "invalid_to"),
            ("/api/v1/me/live/guide?group=News&from=1700001000&to=1700001000", "to_must_be_after_from"),
            ("/api/v1/me/live/guide?group=News&from=1700001000&to=1700000000", "to_must_be_after_from"),
            ("/api/v1/me/live/guide?group=News&from=1700000000&to=1700200000", "window_exceeds_48_hours"),
        ] {
            let (status, _, body) = call(&app, Method::GET, uri, &ok).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            let err: UserLiveErrorDto = serde_json::from_slice(&body).unwrap();
            assert_eq!(err.error, expected_code, "{uri}");
        }

        // Clamped limits do not error
        let (sc_clamp, _, _) = call(&app, Method::GET, "/api/v1/me/live/channels?group=News&limit=9999", &ok).await;
        assert_eq!(sc_clamp, StatusCode::OK);
        let (sg_clamp, _, _) = call(&app, Method::GET, "/api/v1/me/live/guide?group=News&limit=9999", &ok).await;
        assert_eq!(sg_clamp, StatusCode::OK);

        // Unauthenticated -> 401
        let req = Request::builder().method("GET").uri("/api/v1/me/live/groups").body(Body::empty()).unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn m3u_guide_reads_m3u_epg_database() {
        let target = make_target("m3u_only", 1, vec![m3u_output()], false);
        let users = vec![TargetUserDto {
            target: "m3u_only".to_string(),
            credentials: vec![user_dto("viewer", true, None, None, None)],
        }];
        let env = setup_env(vec![target], users);
        let cfg = env.app_state.app_config.config.load_full();

        store_m3u(&cfg, "m3u_only", vec![m3u_live_item(5, 1, "Sports", "ES", 1, "", Some("es.epg"), false)]);
        let epg_path = m3u_get_epg_file_path_for_target(&get_target_storage_path(&cfg, "m3u_only").unwrap());
        let mut prog = EpgProgramme::new(1_700_000_000, 1_700_003_600, "es.epg".intern());
        prog.title = Some("Match".intern());
        store_epg(&epg_path, &[EpgChannel { id: "es.epg".intern(), title: None, icon: None, programmes: vec![prog] }]);

        let app = router(&env.app_state);
        let token = create_jwt_api_user(&env.web_auth, "viewer", UserId::api("viewer")).unwrap();
        let (status, _, body) =
            call(&app, Method::GET, "/api/v1/me/live/guide?group=Sports&from=1700000000&to=1700003600", &token).await;
        assert_eq!(status, StatusCode::OK);
        let page: UserLivePageDto<UserLiveGuideChannelDto> = serde_json::from_slice(&body).unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].programmes.len(), 1);
        assert_eq!(page.items[0].programmes[0].title, "Match");
    }

    #[tokio::test]
    async fn missing_group_search_and_single_channel_guide() {
        let target = make_target("main", 1, vec![xtream_output()], false);
        let users = vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![user_dto("alice", true, Some(r#"Group != "Hidden""#), None, None)],
        }];
        let env = setup_env(vec![target], users);
        let cfg = env.app_state.app_config.config.load_full();

        store_xtream_live(
            &cfg,
            "main",
            vec![
                xtream_live_item(30, 1, "Sports", "Sports One", 201, "", None, false),
                xtream_live_item(10, 2, "News", "News One", 101, "", Some("n1.epg"), false),
                xtream_live_item(40, 3, "Hidden", "Hidden News", 301, "", None, false),
                xtream_live_item(20, 4, "News", "news Two", 102, "", None, false),
                xtream_live_item(50, 5, "Sports", "News Sport", 202, "", Some("s1.epg"), false),
            ],
        );
        let epg_path = xtream_get_epg_file_path_for_target(&xtream_get_storage_path(&cfg, "main").unwrap());
        let mut news_prog = EpgProgramme::new(1_700_004_000, 1_700_007_000, "n1.epg".intern());
        news_prog.title = Some("Match".intern());
        news_prog.desc = Some("Live game".intern());
        let mut sport_prog = EpgProgramme::new(1_700_004_000, 1_700_007_000, "s1.epg".intern());
        sport_prog.title = Some("Show".intern());
        sport_prog.desc = Some("Talk".intern());
        store_epg(
            &epg_path,
            &[
                EpgChannel { id: "n1.epg".intern(), title: None, icon: None, programmes: vec![news_prog] },
                EpgChannel { id: "s1.epg".intern(), title: None, icon: None, programmes: vec![sport_prog] },
            ],
        );

        let app = router(&env.app_state);
        let token = create_jwt_api_user(&env.web_auth, "alice", UserId::api("alice")).unwrap();
        let ids = |body: &[u8]| -> Vec<u32> {
            serde_json::from_slice::<UserLivePageDto<UserLiveChannelDto>>(body)
                .unwrap()
                .items
                .into_iter()
                .map(|channel| channel.virtual_id)
                .collect()
        };

        // No group: every visible channel in playlist order, the hidden one never appears.
        let (status, _, body) = call(&app, Method::GET, "/api/v1/me/live/channels", &token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ids(&body), vec![30, 10, 20, 50]);

        // Search alone spans the groups and ignores case.
        let (status, _, body) = call(&app, Method::GET, "/api/v1/me/live/channels?search=news", &token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ids(&body), vec![10, 20, 50]);

        // Search with a group stays inside the group.
        let (status, _, body) =
            call(&app, Method::GET, "/api/v1/me/live/channels?group=News&search=NEWS", &token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ids(&body), vec![10, 20]);

        // Paging walks the search result without gaps or doubles.
        let (status, _, body) =
            call(&app, Method::GET, "/api/v1/me/live/channels?search=news&offset=0&limit=2", &token).await;
        assert_eq!(status, StatusCode::OK);
        let first: UserLivePageDto<UserLiveChannelDto> = serde_json::from_slice(&body).unwrap();
        assert_eq!(first.items.iter().map(|channel| channel.virtual_id).collect::<Vec<_>>(), vec![10, 20]);
        assert_eq!(first.next_offset, Some(2));
        let (status, _, body) =
            call(&app, Method::GET, "/api/v1/me/live/channels?search=news&offset=2&limit=2", &token).await;
        assert_eq!(status, StatusCode::OK);
        let second: UserLivePageDto<UserLiveChannelDto> = serde_json::from_slice(&body).unwrap();
        assert_eq!(second.items.iter().map(|channel| channel.virtual_id).collect::<Vec<_>>(), vec![50]);
        assert_eq!(second.next_offset, None);

        // A blank search counts as no search; a blank group stays an error.
        let (status, _, body) =
            call(&app, Method::GET, "/api/v1/me/live/channels?group=News&search=%20%20", &token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ids(&body), vec![10, 20]);
        let (status, _, body) = call(&app, Method::GET, "/api/v1/me/live/channels?group=%20", &token).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["error"], "invalid_group");

        let window = "from=1700003600&to=1700010000";

        // The guide without a group lists every visible channel with its programmes.
        let (status, _, body) = call(&app, Method::GET, &format!("/api/v1/me/live/guide?{window}"), &token).await;
        assert_eq!(status, StatusCode::OK);
        let guide: UserLivePageDto<UserLiveGuideChannelDto> = serde_json::from_slice(&body).unwrap();
        assert_eq!(guide.items.iter().map(|channel| channel.virtual_id).collect::<Vec<_>>(), vec![30, 10, 20, 50]);
        assert_eq!(guide.items[1].programmes.len(), 1);
        assert_eq!(guide.items[1].programmes[0].description, "", "a list leaves the descriptions out");

        // The guide search spans the groups; the single channel needs no group.
        let (status, _, body) =
            call(&app, Method::GET, &format!("/api/v1/me/live/guide?search=news&{window}"), &token).await;
        assert_eq!(status, StatusCode::OK);
        let guide: UserLivePageDto<UserLiveGuideChannelDto> = serde_json::from_slice(&body).unwrap();
        assert_eq!(guide.items.iter().map(|channel| channel.virtual_id).collect::<Vec<_>>(), vec![10, 20, 50]);

        let (status, _, body) =
            call(&app, Method::GET, &format!("/api/v1/me/live/guide?channel=50&{window}"), &token).await;
        assert_eq!(status, StatusCode::OK);
        let guide: UserLivePageDto<UserLiveGuideChannelDto> = serde_json::from_slice(&body).unwrap();
        assert_eq!(guide.items.iter().map(|channel| channel.virtual_id).collect::<Vec<_>>(), vec![50]);
        assert_eq!(guide.items[0].programmes[0].description, "Talk");
        assert_eq!(guide.next_offset, None);

        // A hidden channel stays hidden by id, and a bad id is an error.
        let (status, _, body) =
            call(&app, Method::GET, &format!("/api/v1/me/live/guide?channel=40&{window}"), &token).await;
        assert_eq!(status, StatusCode::OK);
        let guide: UserLivePageDto<UserLiveGuideChannelDto> = serde_json::from_slice(&body).unwrap();
        assert_eq!(guide.items, Vec::new());
        let (status, _, body) = call(&app, Method::GET, "/api/v1/me/live/guide?channel=abc", &token).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["error"], "invalid_channel");
    }
}
