//! Web player shelf API under `/api/v1/me/shelf`:
//! - `GET /favourites`: paged visible favourites of the caller, newest first
//! - `PUT /favourites/{kind}/{virtual_id}`: add one favourite
//! - `DELETE /favourites/{kind}/{virtual_id}`: remove one favourite
//! - `GET /teams`: all favourite teams of the caller, newest first
//! - `PUT /teams/{id}`: add or update one favourite team
//! - `DELETE /teams/{id}`: remove one favourite team
//! - `GET /continue`: unfinished titles and next episodes from watch progress, newest first

use crate::{
    api::{
        api_utils::{recording_vod_applies, visible_recording_entries},
        auth_middleware::ApiUserContext,
        endpoints::{
            hls_api::user_allows_entry_filter, me_catalog_api::target_skips_cluster,
            xmltv_api::rewrite_epg_resource_icon,
        },
        model::AppState,
    },
    model::{ConfigTarget, ProxyUserCredentials},
};
use axum::{
    extract::{rejection::JsonRejection, Path, Query, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, put},
    Json, Router,
};
use shared::{
    model::{
        ContinueWatchingItemDto, M3uPlaylistItem, PlayerFavouriteItemDto, PlayerFavouriteKind, PlayerFavouritesPageDto,
        PlayerTeamDto, PlayerTeamRequest, PlaylistItemType, SeriesStreamDetailEpisodeProperties, StreamProperties,
        TargetType, UserLiveErrorDto, VirtualId, WatchProgressDto, WatchProgressKind, XtreamCluster,
        XtreamPlaylistItem,
    },
    utils::concat_path_leading_slash,
};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};
use tuliprox_core::model::VodCatalogueSources;
use tuliprox_dvr::recording::recording_queue::RecordingVodEntry;
use tuliprox_repository::{
    get_target_id_mapping_file, get_target_storage_path,
    player_favourites_repository::{
        add_favourite, favourites_path, list_favourites, remove_favourite, FavouritesError,
    },
    player_teams_repository::{add_team, list_teams, remove_team, teams_path, TeamsError},
    user_get_bouquet_filter,
    watch_progress_repository::{get_progress_list, watch_progress_path, MAX_PROGRESS_ENTRIES_PER_USER},
    xtream_get_item_for_stream_id, BPlusTreeQuery, M3uUserItemLookup, UserBouquetFilter, VirtualIdRecord,
    XtreamUserItemLookup,
};

const DEFAULT_FAVOURITES_LIMIT: usize = 100;
const MAX_FAVOURITES_LIMIT: usize = 500;
const DEFAULT_CONTINUE_LIMIT: usize = 20;
const MAX_CONTINUE_LIMIT: usize = 50;
const MAX_TEAM_NAME_CHARS: usize = 128;
const MAX_TEAM_LEAGUE_CHARS: usize = 64;

type Params = HashMap<String, String>;
type ApiErr = (StatusCode, &'static str);

/// Registers `/api/v1/me/shelf/*` routes for `me_player_api_register`.
pub(super) fn me_shelf_api_router() -> Router<Arc<AppState>> {
    Router::new().nest(
        "/shelf",
        Router::new()
            .route("/favourites", get(get_me_shelf_favourites))
            .route("/favourites/{kind}/{virtual_id}", put(put_me_shelf_favourite).delete(delete_me_shelf_favourite))
            .route("/teams", get(get_me_shelf_teams))
            .route("/teams/{id}", put(put_me_shelf_team).delete(delete_me_shelf_team))
            .route("/continue", get(get_me_shelf_continue)),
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

fn no_content_response() -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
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

fn parse_kind_str(raw: &str) -> Result<PlayerFavouriteKind, ApiErr> {
    raw.trim().parse::<PlayerFavouriteKind>().map_err(|()| (StatusCode::BAD_REQUEST, "invalid_kind"))
}

fn parse_optional_kind(params: &Params) -> Result<Option<PlayerFavouriteKind>, ApiErr> {
    params.get("kind").map(|raw| parse_kind_str(raw)).transpose()
}

fn parse_virtual_id_str(raw: &str) -> Result<u32, ApiErr> {
    let parsed = raw.trim().parse::<u32>().map_err(|_| (StatusCode::BAD_REQUEST, "invalid_virtual_id"))?;
    if parsed == 0 {
        return Err((StatusCode::BAD_REQUEST, "invalid_virtual_id"));
    }
    Ok(parsed)
}

/// A favourite team id: ASCII alphanumerics and `:`, `.`, `_`, `-`, 1 to 128 chars.
fn parse_team_id(raw: &str) -> Result<String, ApiErr> {
    let valid = !raw.is_empty()
        && raw.len() <= 128
        && raw.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'.' | b'_' | b'-'));
    if valid {
        Ok(raw.to_string())
    } else {
        Err((StatusCode::BAD_REQUEST, "invalid_team"))
    }
}

/// One validated team text field (team name or league), trimmed.
fn parse_team_field(value: &str, max_chars: usize) -> Option<String> {
    let trimmed = value.trim();
    let chars = trimmed.chars().count();
    if chars == 0 || chars > max_chars || trimmed.chars().any(char::is_control) {
        return None;
    }
    Some(trimmed.to_string())
}

fn parse_limit(params: &Params, default_limit: usize, max_limit: usize) -> Result<usize, ApiErr> {
    match params.get("limit") {
        Some(raw) => {
            let parsed = raw.trim().parse::<usize>().map_err(|_| (StatusCode::BAD_REQUEST, "invalid_limit"))?;
            if parsed == 0 {
                return Err((StatusCode::BAD_REQUEST, "invalid_limit"));
            }
            Ok(parsed.min(max_limit))
        }
        None => Ok(default_limit),
    }
}

fn parse_paging(params: &Params, default_limit: usize, max_limit: usize) -> Result<(usize, usize), ApiErr> {
    let offset = match params.get("offset") {
        Some(raw) => raw.trim().parse::<usize>().map_err(|_| (StatusCode::BAD_REQUEST, "invalid_offset"))?,
        None => 0,
    };
    let limit = parse_limit(params, default_limit, max_limit)?;
    Ok((offset, limit))
}

fn current_unix_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn resolve_user_favourites_path(app_state: &AppState, api_user: &ApiUserContext) -> Result<PathBuf, ApiErr> {
    let paths = app_state.app_config.paths.load();
    favourites_path(std::path::Path::new(&paths.config_path), &api_user.user.username)
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "failed_reading_favourites"))
}

fn resolve_user_teams_path(app_state: &AppState, api_user: &ApiUserContext) -> Result<PathBuf, ApiErr> {
    let paths = app_state.app_config.paths.load();
    teams_path(std::path::Path::new(&paths.config_path), &api_user.user.username)
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "failed_reading_teams"))
}

struct ResolvedDisplayItem {
    name: String,
    logo: String,
    group: String,
    series_virtual_id: Option<u32>,
}

struct NextEpisode {
    virtual_id: u32,
    title: String,
    logo: String,
    duration_secs: Option<u32>,
}

struct ResolvedEpisode {
    display: ResolvedDisplayItem,
    next: Option<NextEpisode>,
}

/// What the caller did with the episodes so far.
#[derive(Default)]
struct EpisodeHistory {
    watched: HashSet<u32>,
    /// Position and length of episodes that were not watched to the end.
    started: HashMap<u32, (u32, Option<u32>)>,
}

impl EpisodeHistory {
    fn new(entries: &[WatchProgressDto]) -> Self {
        let mut history = Self::default();
        for entry in entries.iter().filter(|entry| entry.kind == WatchProgressKind::Episode) {
            if entry.watched {
                history.watched.insert(entry.item_id);
            } else {
                history.started.insert(entry.item_id, (entry.position_secs, entry.duration_secs));
            }
        }
        history
    }
}

fn continue_item(entry: &WatchProgressDto, display: ResolvedDisplayItem) -> ContinueWatchingItemDto {
    ContinueWatchingItemDto {
        kind: entry.kind,
        virtual_id: entry.item_id,
        name: display.name,
        logo: display.logo,
        group: display.group,
        position_secs: entry.position_secs,
        duration_secs: entry.duration_secs,
        updated_at: entry.updated_at,
        series_virtual_id: display.series_virtual_id,
        next: false,
        recording_id: None,
    }
}

struct ShelfItemResolver<'a> {
    app_state: &'a AppState,
    user: &'a ProxyUserCredentials,
    target: &'a ConfigTarget,
    resource_url: String,
    encrypt_secret: [u8; 16],
    xtream_lookup: Option<XtreamUserItemLookup<'a>>,
    m3u_lookup: Option<M3uUserItemLookup<'a>>,
    xtream_bouquet_filters: HashMap<XtreamCluster, Option<UserBouquetFilter>>,
    vod_sources: Option<VodCatalogueSources>,
    recordings: Option<HashMap<u32, RecordingVodEntry>>,
}

/// The series an episode belongs to, also for an episode that is stored on its own as well.
pub(super) async fn episode_series_id(app_state: &AppState, target: &ConfigTarget, episode_vid: u32) -> Option<u32> {
    if target.use_memory_cache {
        let playlists = app_state.playlists.data.read().await;
        if let Some(record) = playlists
            .get(target.name.as_str())
            .and_then(|s| s.id_mapping.as_ref())
            .and_then(|m| m.query(&VirtualId::new(episode_vid)))
        {
            if record.item_type.is_series() && record.parent_virtual_id.get() > 0 {
                return Some(record.parent_virtual_id.get());
            }
            return None;
        }
    }
    let mapping_file = {
        let config = app_state.app_config.config.load();
        let target_path = get_target_storage_path(&config, target.name.as_str())?;
        get_target_id_mapping_file(&target_path)
    };
    if !crate::utils::file_exists_async(&mapping_file).await {
        return None;
    }
    let file_lock = app_state.app_config.file_locks.read_lock(&mapping_file).await;
    tokio::task::spawn_blocking(move || {
        let _guard = file_lock;
        let mut query = BPlusTreeQuery::<u32, VirtualIdRecord>::try_new(&mapping_file).ok()?;
        let record = query.query_zero_copy(&episode_vid).ok()??;
        (record.item_type.is_series() && record.parent_virtual_id.get() > 0).then_some(record.parent_virtual_id.get())
    })
    .await
    .ok()?
}

impl<'a> ShelfItemResolver<'a> {
    fn new(app_state: &'a AppState, api_user: &'a ApiUserContext) -> Self {
        let resource_url = {
            let config = app_state.app_config.config.load();
            let web_ui_path = config.web_ui.as_ref().and_then(|web_ui| web_ui.path.as_ref()).map_or("", String::as_str);
            concat_path_leading_slash(web_ui_path, "api/v1/playlist/resource")
        };
        Self {
            app_state,
            user: &api_user.user,
            target: &api_user.target,
            resource_url,
            encrypt_secret: app_state.get_encrypt_secret(),
            xtream_lookup: None,
            m3u_lookup: None,
            xtream_bouquet_filters: HashMap::new(),
            vod_sources: None,
            recordings: None,
        }
    }

    fn rewrite_logo(&self, logo: &str, logo_small: &str) -> String {
        let raw_logo = if logo.is_empty() { logo_small } else { logo };
        if raw_logo.is_empty() {
            String::new()
        } else {
            rewrite_epg_resource_icon(&self.encrypt_secret, &self.resource_url, Some(Arc::from(raw_logo)))
                .map(|rewritten| rewritten.to_string())
                .unwrap_or_default()
        }
    }

    fn display_from_xtream(&self, item: &XtreamPlaylistItem, series_virtual_id: Option<u32>) -> ResolvedDisplayItem {
        let name = if item.name.is_empty() { item.title.to_string() } else { item.name.to_string() };
        ResolvedDisplayItem {
            name,
            logo: self.rewrite_logo(&item.logo, &item.logo_small),
            group: item.group.to_string(),
            series_virtual_id,
        }
    }

    fn display_from_m3u(&self, item: &M3uPlaylistItem, series_virtual_id: Option<u32>) -> ResolvedDisplayItem {
        let name = if item.name.is_empty() { item.title.to_string() } else { item.name.to_string() };
        ResolvedDisplayItem {
            name,
            logo: self.rewrite_logo(&item.logo, &item.logo_small),
            group: item.group.to_string(),
            series_virtual_id,
        }
    }

    async fn xtream_lookup(&mut self) -> Option<&XtreamUserItemLookup<'a>> {
        if self.xtream_lookup.is_none() {
            let lookup = XtreamUserItemLookup::new(
                &self.app_state.app_config,
                &self.app_state.playlists,
                self.target,
                self.user,
                &[XtreamCluster::Live, XtreamCluster::Video, XtreamCluster::Series],
            )
            .await;
            self.xtream_lookup = Some(lookup);
        }
        self.xtream_lookup.as_ref()
    }

    async fn m3u_lookup(&mut self) -> Option<&M3uUserItemLookup<'a>> {
        if self.m3u_lookup.is_none() {
            self.m3u_lookup =
                M3uUserItemLookup::new(&self.app_state.app_config, &self.app_state.playlists, self.target, self.user)
                    .await
                    .ok();
        }
        self.m3u_lookup.as_ref()
    }

    async fn xtream_bouquet(&mut self, cluster: XtreamCluster) -> Option<&UserBouquetFilter> {
        if !self.xtream_bouquet_filters.contains_key(&cluster) {
            let filter =
                user_get_bouquet_filter(&self.app_state.app_config, &self.user.username, TargetType::Xtream, cluster)
                    .await;
            self.xtream_bouquet_filters.insert(cluster, filter);
        }
        self.xtream_bouquet_filters.get(&cluster).and_then(Option::as_ref)
    }

    fn vod_sources(&mut self) -> &VodCatalogueSources {
        self.vod_sources.get_or_insert_with(|| self.app_state.app_config.vod_catalogue_sources(&self.target.name))
    }

    fn target_skips(&self, cluster: XtreamCluster) -> bool {
        target_skips_cluster(self.app_state, &self.target.name, cluster)
    }

    fn xtream_cluster_allowed(&mut self, cluster: XtreamCluster) -> bool {
        if !self.user.allows_cluster(cluster) || self.target_skips(cluster) {
            return false;
        }
        if cluster == XtreamCluster::Video && self.vod_sources().is_empty() {
            return false;
        }
        true
    }

    fn xtream_item_visible(
        &mut self,
        cluster: XtreamCluster,
        item: &XtreamPlaylistItem,
        bouquet: Option<&UserBouquetFilter>,
    ) -> bool {
        if !self.user.allows_item_type(item.item_type) {
            return false;
        }
        if cluster == XtreamCluster::Video && self.vod_sources().owner_of(&item.input_name).is_none() {
            return false;
        }
        if bouquet.is_some_and(|filter| !filter.allows(&item.group)) {
            return false;
        }
        user_allows_entry_filter(self.user, item)
    }

    async fn query_xtream_memory_cluster(
        &self,
        cluster: XtreamCluster,
        virtual_id: u32,
    ) -> (bool, Option<XtreamPlaylistItem>) {
        if !self.target.use_memory_cache {
            return (false, None);
        }
        let playlists = self.app_state.playlists.data.read().await;
        let Some(xtream_storage) = playlists.get(self.target.name.as_str()).and_then(|s| s.xtream.as_ref()) else {
            return (false, None);
        };
        let (tree, _) = xtream_storage.get_cluster(cluster);
        if tree.is_empty() {
            return (false, None);
        }
        (true, tree.query(&virtual_id).cloned())
    }

    async fn resolve_favourite(&mut self, kind: PlayerFavouriteKind, virtual_id: u32) -> Option<ResolvedDisplayItem> {
        if self.target.has_output(TargetType::Xtream) {
            return self.resolve_xtream_favourite(kind, virtual_id).await;
        }
        if self.target.has_output(TargetType::M3u) {
            return self.resolve_m3u_favourite(kind, virtual_id).await;
        }
        None
    }

    async fn resolve_xtream_favourite(
        &mut self,
        kind: PlayerFavouriteKind,
        virtual_id: u32,
    ) -> Option<ResolvedDisplayItem> {
        let cluster = favourite_kind_cluster(kind);
        if !self.xtream_cluster_allowed(cluster) {
            return None;
        }
        let (cache_loaded, cached_item) = self.query_xtream_memory_cluster(cluster, virtual_id).await;
        let item = if cache_loaded {
            let item = cached_item?;
            let bouquet = self.xtream_bouquet(cluster).await.cloned();
            if !self.xtream_item_visible(cluster, &item, bouquet.as_ref()) {
                return None;
            }
            item
        } else {
            self.xtream_lookup().await?.get(virtual_id, cluster).await?
        };
        if !item_type_matches_favourite_kind(item.item_type, kind) {
            return None;
        }
        Some(self.display_from_xtream(&item, None))
    }

    async fn resolve_m3u_favourite(
        &mut self,
        kind: PlayerFavouriteKind,
        virtual_id: u32,
    ) -> Option<ResolvedDisplayItem> {
        if self.target_skips(favourite_kind_cluster(kind)) {
            return None;
        }
        let item = self.m3u_lookup().await?.get(virtual_id).await?;
        if !item_type_matches_favourite_kind(item.item_type, kind) {
            return None;
        }
        Some(self.display_from_m3u(&item, None))
    }

    /// The first episode after `episode_vid` that was not watched. Specials never follow a regular season.
    fn next_episode(
        &self,
        props: Option<&StreamProperties>,
        episode_vid: u32,
        watched: &HashSet<u32>,
    ) -> Option<NextEpisode> {
        let Some(StreamProperties::Series(series)) = props else {
            return None;
        };
        let episodes = series.details.as_ref()?.episodes.as_ref()?;
        let current = episodes.iter().find(|ep| ep.id == episode_vid)?;
        let place = |ep: &SeriesStreamDetailEpisodeProperties| (ep.season, ep.episode_num);
        episodes
            .iter()
            .filter(|ep| ep.id != 0 && place(ep) > place(current) && (current.season > 0 || ep.season == 0))
            .filter(|ep| !watched.contains(&ep.id))
            .min_by_key(|ep| place(ep))
            .map(|ep| NextEpisode {
                virtual_id: ep.id,
                title: ep.title.to_string(),
                logo: self.rewrite_logo(&ep.movie_image, ""),
                duration_secs: (ep.duration_secs > 0).then_some(ep.duration_secs),
            })
    }

    /// The series of an episode and its card: the episode itself, or the next one after a watched one.
    async fn continue_episode(
        &mut self,
        entry: &WatchProgressDto,
        history: &EpisodeHistory,
    ) -> (Option<u32>, Option<ContinueWatchingItemDto>) {
        let Some(episode) = self.resolve_episode(entry.item_id, entry.series_id, &history.watched).await else {
            return (None, None);
        };
        let series = episode.display.series_virtual_id;
        if !entry.watched {
            return (series, Some(continue_item(entry, episode.display)));
        }
        let Some(next) = episode.next else {
            return (series, None);
        };
        let mut display = episode.display;
        if !next.title.is_empty() {
            display.name = next.title;
        }
        if !next.logo.is_empty() {
            display.logo = next.logo;
        }
        let mut item = continue_item(entry, display);
        item.virtual_id = next.virtual_id;
        if let Some((position_secs, duration_secs)) = history.started.get(&next.virtual_id) {
            item.position_secs = *position_secs;
            item.duration_secs = duration_secs.or(next.duration_secs);
        } else {
            item.position_secs = 0;
            item.duration_secs = next.duration_secs;
            item.next = true;
        }
        (series, Some(item))
    }

    /// Completed recordings the caller can play, by their play id. Read once per request.
    async fn recording(&mut self, virtual_id: u32) -> Option<&RecordingVodEntry> {
        if self.recordings.is_none() {
            let entries = if recording_vod_applies(self.app_state, self.user, self.target) {
                visible_recording_entries(self.app_state, self.user, self.target).await
            } else {
                Vec::new()
            };
            self.recordings = Some(entries.into_iter().map(|entry| (entry.vod_id, entry)).collect());
        }
        self.recordings.as_ref()?.get(&virtual_id)
    }

    async fn continue_recording(&mut self, entry: &WatchProgressDto) -> Option<ContinueWatchingItemDto> {
        let recording = self.recording(entry.item_id).await?;
        let display = ResolvedDisplayItem {
            name: recording.title.clone(),
            logo: String::new(),
            group: recording.recording.channel_name.clone().unwrap_or_default(),
            series_virtual_id: None,
        };
        let recording_id = Some(recording.uuid.clone());
        Some(ContinueWatchingItemDto { recording_id, ..continue_item(entry, display) })
    }

    async fn resolve_episode(
        &mut self,
        episode_vid: u32,
        stored_series_id: Option<u32>,
        watched: &HashSet<u32>,
    ) -> Option<ResolvedEpisode> {
        let parent_vid = episode_series_id(self.app_state, self.target, episode_vid).await;
        let series_virtual_id = parent_vid.or_else(|| stored_series_id.filter(|&id| id > 0));
        if self.target.has_output(TargetType::Xtream) {
            return self.resolve_xtream_episode(episode_vid, parent_vid, series_virtual_id, watched).await;
        }
        if self.target.has_output(TargetType::M3u) && !self.target_skips(XtreamCluster::Series) {
            let item = self.m3u_lookup().await?.get(episode_vid).await?;
            if !item.item_type.is_series() {
                return None;
            }
            return Some(ResolvedEpisode {
                display: self.display_from_m3u_episode(&item, episode_vid, series_virtual_id),
                next: self.next_episode(item.additional_properties.as_ref(), episode_vid, watched),
            });
        }
        None
    }

    async fn resolve_xtream_episode(
        &mut self,
        episode_vid: u32,
        parent_vid: Option<u32>,
        series_virtual_id: Option<u32>,
        watched: &HashSet<u32>,
    ) -> Option<ResolvedEpisode> {
        if !self.xtream_cluster_allowed(XtreamCluster::Series) {
            return None;
        }
        let item = self.load_xtream_episode_item(episode_vid, parent_vid).await?;
        if !item.item_type.is_series() || !self.user.allows_item_type(item.item_type) {
            return None;
        }
        let bouquet = self.xtream_bouquet(XtreamCluster::Series).await.cloned();
        if !self.xtream_item_visible(XtreamCluster::Series, &item, bouquet.as_ref()) {
            return None;
        }
        let next = if watched.contains(&episode_vid) {
            self.next_xtream_episode(&item, episode_vid, series_virtual_id, watched, bouquet.as_ref()).await
        } else {
            None
        };
        Some(ResolvedEpisode { display: self.display_from_xtream_episode(&item, episode_vid, series_virtual_id), next })
    }

    /// The next episode the caller may see. An episode is often stored on its own or, in the
    /// memory cache, without the list of its series; the series is read from disk then.
    async fn next_xtream_episode(
        &mut self,
        item: &XtreamPlaylistItem,
        episode_vid: u32,
        series_virtual_id: Option<u32>,
        watched: &HashSet<u32>,
        bouquet: Option<&UserBouquetFilter>,
    ) -> Option<NextEpisode> {
        let mut next = self.next_episode(item.additional_properties.as_ref(), episode_vid, watched);
        if next.is_none() {
            let series = xtream_get_item_for_stream_id(
                series_virtual_id?,
                &self.app_state.app_config,
                &self.app_state.playlists,
                self.target,
                Some(XtreamCluster::Series),
            )
            .await
            .ok()?;
            next = self.next_episode(series.additional_properties.as_ref(), episode_vid, watched);
        }
        let next = next?;
        let stored = self.load_xtream_episode_item(next.virtual_id, series_virtual_id).await?;
        self.xtream_item_visible(XtreamCluster::Series, &stored, bouquet).then_some(next)
    }

    async fn load_xtream_episode_item(&self, episode_vid: u32, parent_vid: Option<u32>) -> Option<XtreamPlaylistItem> {
        if self.target.use_memory_cache {
            let playlists = self.app_state.playlists.data.read().await;
            if let Some(xtream_storage) = playlists.get(self.target.name.as_str()).and_then(|s| s.xtream.as_ref()) {
                if let Some(ep) = xtream_storage.series.query(&episode_vid).filter(|i| i.item_type.is_series()) {
                    return Some(ep.clone());
                }
                if let Some(pid) = parent_vid {
                    if let Some(parent) = xtream_storage.series.query(&pid) {
                        let mut cloned = parent.clone();
                        cloned.virtual_id = VirtualId::new(episode_vid);
                        cloned.item_type = PlaylistItemType::Series;
                        return Some(cloned);
                    }
                }
                if !xtream_storage.series.is_empty() {
                    return None;
                }
            }
        }
        xtream_get_item_for_stream_id(
            episode_vid,
            &self.app_state.app_config,
            &self.app_state.playlists,
            self.target,
            Some(XtreamCluster::Series),
        )
        .await
        .ok()
    }

    fn display_from_xtream_episode(
        &self,
        item: &XtreamPlaylistItem,
        episode_vid: u32,
        series_virtual_id: Option<u32>,
    ) -> ResolvedDisplayItem {
        let mut display = self.display_from_xtream(item, series_virtual_id);
        self.apply_episode_details(item.additional_properties.as_ref(), episode_vid, &mut display);
        display
    }

    fn display_from_m3u_episode(
        &self,
        item: &M3uPlaylistItem,
        episode_vid: u32,
        series_virtual_id: Option<u32>,
    ) -> ResolvedDisplayItem {
        let mut display = self.display_from_m3u(item, series_virtual_id);
        self.apply_episode_details(item.additional_properties.as_ref(), episode_vid, &mut display);
        display
    }

    fn apply_episode_details(
        &self,
        props: Option<&StreamProperties>,
        episode_vid: u32,
        display: &mut ResolvedDisplayItem,
    ) {
        let Some(StreamProperties::Series(series)) = props else {
            return;
        };
        let Some(ep) = series
            .details
            .as_ref()
            .and_then(|d| d.episodes.as_ref())
            .and_then(|eps| eps.iter().find(|ep| ep.id == episode_vid))
        else {
            return;
        };
        if !ep.title.is_empty() {
            display.name = ep.title.to_string();
        }
        if !ep.movie_image.is_empty() {
            display.logo = self.rewrite_logo(&ep.movie_image, "");
        }
    }
}

const fn favourite_kind_cluster(kind: PlayerFavouriteKind) -> XtreamCluster {
    match kind {
        PlayerFavouriteKind::Live => XtreamCluster::Live,
        PlayerFavouriteKind::Movie => XtreamCluster::Video,
        PlayerFavouriteKind::Series => XtreamCluster::Series,
    }
}

fn item_type_matches_favourite_kind(item_type: PlaylistItemType, kind: PlayerFavouriteKind) -> bool {
    match kind {
        PlayerFavouriteKind::Live => item_type.is_live(),
        PlayerFavouriteKind::Movie => item_type.is_video(),
        PlayerFavouriteKind::Series => item_type.is_series_info(),
    }
}

/// Lists paged visible favourites of the caller, newest first.
pub async fn get_me_shelf_favourites(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Query(params): Query<Params>,
) -> Response {
    if let Err((status, code)) = ensure_web_player_enabled(&api_user) {
        return error_response(status, code);
    }
    let kind_filter = match parse_optional_kind(&params) {
        Ok(kind) => kind,
        Err((status, code)) => return error_response(status, code),
    };
    let (offset, limit) = match parse_paging(&params, DEFAULT_FAVOURITES_LIMIT, MAX_FAVOURITES_LIMIT) {
        Ok(paging) => paging,
        Err((status, code)) => return error_response(status, code),
    };
    let fav_path = match resolve_user_favourites_path(&app_state, &api_user) {
        Ok(path) => path,
        Err((status, code)) => return error_response(status, code),
    };
    let Ok(entries) = list_favourites(&fav_path, &app_state.app_config.file_locks, kind_filter).await else {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed_reading_favourites");
    };

    let mut resolver = ShelfItemResolver::new(&app_state, &api_user);
    let mut visible_index = 0usize;
    let mut items = Vec::with_capacity(limit.min(entries.len()));
    let mut has_more = false;

    for entry in entries {
        let Some(display) = resolver.resolve_favourite(entry.kind, entry.virtual_id).await else {
            continue;
        };
        let idx = visible_index;
        visible_index += 1;
        if idx < offset {
            continue;
        }
        if items.len() >= limit {
            has_more = true;
            break;
        }
        items.push(PlayerFavouriteItemDto {
            kind: entry.kind,
            virtual_id: entry.virtual_id,
            name: display.name,
            logo: display.logo,
            group: display.group,
            added_at: entry.added_at,
        });
    }

    let next_offset = if has_more { offset.checked_add(items.len()) } else { None };
    private_json_response(&PlayerFavouritesPageDto { items, next_offset })
}

/// Adds one visible item to the caller's favourites.
pub async fn put_me_shelf_favourite(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path((kind_raw, vid_raw)): Path<(String, String)>,
) -> Response {
    if let Err((status, code)) = ensure_web_player_enabled(&api_user) {
        return error_response(status, code);
    }
    let kind = match parse_kind_str(&kind_raw) {
        Ok(kind) => kind,
        Err((status, code)) => return error_response(status, code),
    };
    let virtual_id = match parse_virtual_id_str(&vid_raw) {
        Ok(vid) => vid,
        Err((status, code)) => return error_response(status, code),
    };
    let fav_path = match resolve_user_favourites_path(&app_state, &api_user) {
        Ok(path) => path,
        Err((status, code)) => return error_response(status, code),
    };

    let mut resolver = ShelfItemResolver::new(&app_state, &api_user);
    if resolver.resolve_favourite(kind, virtual_id).await.is_none() {
        return error_response(StatusCode::NOT_FOUND, "not_found");
    }

    let app_config = Arc::clone(&app_state.app_config);
    let username = api_user.user.username.clone();
    match add_favourite(&fav_path, &app_state.app_config.file_locks, kind, virtual_id, current_unix_secs(), move || {
        app_config.get_target_for_username(&username).is_some()
    })
    .await
    {
        Ok(()) => no_content_response(),
        Err(FavouritesError::TooManyFavourites) => error_response(StatusCode::CONFLICT, "too_many_favourites"),
        Err(FavouritesError::UserNotFound) => error_response(StatusCode::UNAUTHORIZED, "unauthorized"),
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed_writing_favourites"),
    }
}

/// Removes one entry from the caller's favourites without checking item visibility.
pub async fn delete_me_shelf_favourite(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path((kind_raw, vid_raw)): Path<(String, String)>,
) -> Response {
    if let Err((status, code)) = ensure_web_player_enabled(&api_user) {
        return error_response(status, code);
    }
    let kind = match parse_kind_str(&kind_raw) {
        Ok(kind) => kind,
        Err((status, code)) => return error_response(status, code),
    };
    let virtual_id = match parse_virtual_id_str(&vid_raw) {
        Ok(vid) => vid,
        Err((status, code)) => return error_response(status, code),
    };
    let fav_path = match resolve_user_favourites_path(&app_state, &api_user) {
        Ok(path) => path,
        Err((status, code)) => return error_response(status, code),
    };

    let app_config = Arc::clone(&app_state.app_config);
    let username = api_user.user.username.clone();
    match remove_favourite(&fav_path, &app_state.app_config.file_locks, kind, virtual_id, move || {
        app_config.get_target_for_username(&username).is_some()
    })
    .await
    {
        Ok(()) => no_content_response(),
        Err(FavouritesError::UserNotFound) => error_response(StatusCode::UNAUTHORIZED, "unauthorized"),
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed_writing_favourites"),
    }
}

/// Lists all favourite teams of the caller, newest first (at most 100, no paging).
pub async fn get_me_shelf_teams(State(app_state): State<Arc<AppState>>, api_user: ApiUserContext) -> Response {
    if let Err((status, code)) = ensure_web_player_enabled(&api_user) {
        return error_response(status, code);
    }
    let teams_path = match resolve_user_teams_path(&app_state, &api_user) {
        Ok(path) => path,
        Err((status, code)) => return error_response(status, code),
    };
    let Ok(entries) = list_teams(&teams_path, &app_state.app_config.file_locks).await else {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed_reading_teams");
    };
    let items: Vec<PlayerTeamDto> =
        entries.into_iter().map(|e| PlayerTeamDto { id: e.id, name: e.name, league: e.league }).collect();
    private_json_response(&items)
}

/// Adds or updates one favourite team of the caller.
pub async fn put_me_shelf_team(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(id_raw): Path<String>,
    body: Result<Json<PlayerTeamRequest>, JsonRejection>,
) -> Response {
    if let Err((status, code)) = ensure_web_player_enabled(&api_user) {
        return error_response(status, code);
    }
    let id = match parse_team_id(&id_raw) {
        Ok(id) => id,
        Err((status, code)) => return error_response(status, code),
    };
    // A body that is not valid JSON gets the team error shape, not the framework rejection.
    let Ok(Json(body)) = body else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_team");
    };
    let (Some(name), Some(league)) =
        (parse_team_field(&body.name, MAX_TEAM_NAME_CHARS), parse_team_field(&body.league, MAX_TEAM_LEAGUE_CHARS))
    else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_team");
    };
    let teams_path = match resolve_user_teams_path(&app_state, &api_user) {
        Ok(path) => path,
        Err((status, code)) => return error_response(status, code),
    };

    let app_config = Arc::clone(&app_state.app_config);
    let username = api_user.user.username.clone();
    match add_team(&teams_path, &app_state.app_config.file_locks, id, name, league, current_unix_secs(), move || {
        app_config.get_target_for_username(&username).is_some()
    })
    .await
    {
        Ok(()) => no_content_response(),
        Err(TeamsError::TooManyTeams) => error_response(StatusCode::CONFLICT, "too_many_teams"),
        Err(TeamsError::UserNotFound) => error_response(StatusCode::UNAUTHORIZED, "unauthorized"),
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed_writing_teams"),
    }
}

/// Removes one favourite team of the caller.
pub async fn delete_me_shelf_team(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(id_raw): Path<String>,
) -> Response {
    if let Err((status, code)) = ensure_web_player_enabled(&api_user) {
        return error_response(status, code);
    }
    let id = match parse_team_id(&id_raw) {
        Ok(id) => id,
        Err((status, code)) => return error_response(status, code),
    };
    let teams_path = match resolve_user_teams_path(&app_state, &api_user) {
        Ok(path) => path,
        Err((status, code)) => return error_response(status, code),
    };

    let app_config = Arc::clone(&app_state.app_config);
    let username = api_user.user.username.clone();
    match remove_team(&teams_path, &app_state.app_config.file_locks, id, move || {
        app_config.get_target_for_username(&username).is_some()
    })
    .await
    {
        Ok(()) => no_content_response(),
        Err(TeamsError::UserNotFound) => error_response(StatusCode::UNAUTHORIZED, "unauthorized"),
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed_writing_teams"),
    }
}

/// Lists unfinished visible movies and episodes from the caller's watch progress, newest first.
pub async fn get_me_shelf_continue(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Query(params): Query<Params>,
) -> Response {
    if !api_user.user.player_features.watch_progress {
        return error_response(StatusCode::FORBIDDEN, "feature_disabled");
    }
    let limit = match parse_limit(&params, DEFAULT_CONTINUE_LIMIT, MAX_CONTINUE_LIMIT) {
        Ok(limit) => limit,
        Err((status, code)) => return error_response(status, code),
    };
    let progress_path = {
        let paths = app_state.app_config.paths.load();
        match watch_progress_path(std::path::Path::new(&paths.config_path), &api_user.user.username) {
            Ok(path) => path,
            Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed_reading_progress"),
        }
    };
    let Ok(progress_entries) =
        get_progress_list(&progress_path, &app_state.app_config.file_locks, None, None, MAX_PROGRESS_ENTRIES_PER_USER)
            .await
    else {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed_reading_progress");
    };

    let mut resolver = ShelfItemResolver::new(&app_state, &api_user);
    let mut items = Vec::with_capacity(limit);

    let history = EpisodeHistory::new(&progress_entries);
    let mut series_done = HashSet::new();
    for entry in &progress_entries {
        // Only the episode of a series that was played last decides how it goes on.
        let entry_series = entry.series_id.filter(|_| entry.kind == WatchProgressKind::Episode);
        if entry_series.is_some_and(|series_id| series_done.contains(&series_id)) {
            continue;
        }
        let mut found_series = None;
        let item = match entry.kind {
            WatchProgressKind::Movie if !entry.watched => resolver
                .resolve_favourite(PlayerFavouriteKind::Movie, entry.item_id)
                .await
                .map(|display| continue_item(entry, display)),
            WatchProgressKind::Recording if !entry.watched => resolver.continue_recording(entry).await,
            WatchProgressKind::Episode => {
                let (series, item) = resolver.continue_episode(entry, &history).await;
                found_series = series;
                item
            }
            WatchProgressKind::Movie | WatchProgressKind::Recording => None,
        };
        let repeated = found_series.is_some_and(|series_id| series_done.contains(&series_id));
        series_done.extend(entry_series.into_iter().chain(found_series));
        let Some(item) = item.filter(|_| !repeated) else {
            continue;
        };
        items.push(item);
        if items.len() >= limit {
            break;
        }
    }

    private_json_response(&items)
}

#[cfg(test)]
#[allow(clippy::too_many_lines, clippy::similar_names)]
mod tests {
    use super::*;
    use crate::{
        api::{
            endpoints::me_player_api::me_player_api_register,
            model::{create_test_app_state, AppState},
        },
        auth::create_jwt_api_user,
        model::{
            ApiProxyConfig, Config, ConfigInput, ConfigSource, ConfigTarget, M3uTargetOutput, SourcesConfig,
            TargetOutput, XtreamTargetOutput,
        },
    };
    use axum::{
        body::{to_bytes, Body},
        http::{HeaderMap, Method, Request, StatusCode},
    };
    use shared::{
        model::{
            ApiProxyConfigDto, ClusterFlags, InputType, M3uPlaylistItem, M3uTargetOutputDto, PlayerFeaturesDto,
            PlayerTeamDto, PlaylistItemType, ProxyUserCredentialsDto, SeriesStreamDetailEpisodeProperties,
            SeriesStreamDetailProperties, SeriesStreamProperties, StreamProperties, TargetUserDto, UUIDType, UserId,
            VirtualId, WatchProgressUpdateDto, WebAuthConfigDto, WebUiConfigDto, XtreamCluster, XtreamPlaylistItem,
            XtreamTargetOutputDto,
        },
        utils::Internable,
    };
    use std::{net::SocketAddr, sync::Arc};
    use tempfile::TempDir;
    use tower::ServiceExt;
    use tuliprox_repository::{
        get_target_id_mapping_file, get_target_storage_path, m3u_get_file_path_for_db,
        player_favourites_repository::{add_favourite, favourites_path},
        playlist_cache_loader::load_target_into_memory_cache,
        watch_progress_repository::{delete_all_progress, update_progress},
        xtream_get_file_path, xtream_get_storage_path, BPlusTree, VirtualIdRecord,
    };

    struct ShelfTestEnv {
        dir: TempDir,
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

    fn make_input(name: &str, id: u16) -> Arc<ConfigInput> {
        Arc::new(ConfigInput {
            id,
            name: name.intern(),
            input_type: InputType::Xtream,
            url: format!("http://{name}.example"),
            enabled: true,
            ..Default::default()
        })
    }

    fn setup_env(targets: Vec<Arc<ConfigTarget>>, users: Vec<TargetUserDto>) -> ShelfTestEnv {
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
        {
            let mut paths = (**app_state.app_config.paths.load()).clone();
            paths.config_path = dir.path().to_string_lossy().into_owned();
            app_state.app_config.paths.store(Arc::new(paths));
        }

        let inputs = vec![make_input("in1", 1)];
        let sources = SourcesConfig {
            inputs,
            sources: vec![ConfigSource { inputs: vec!["in1".intern()], targets }],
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
        ShelfTestEnv { dir, app_state, web_auth }
    }

    fn user_dto(
        username: &str,
        web_player: bool,
        watch_progress: bool,
        filter: Option<&str>,
        clusters: Option<ClusterFlags>,
    ) -> ProxyUserCredentialsDto {
        ProxyUserCredentialsDto {
            username: username.to_string(),
            password: "pass".to_string(),
            ui_enabled: true,
            max_connections: 2,
            filter: filter.map(str::to_string),
            output_clusters: clusters,
            player_features: Some(PlayerFeaturesDto {
                web_player: Some(web_player),
                watch_progress: Some(watch_progress),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn xtream_output() -> TargetOutput {
        TargetOutput::Xtream(XtreamTargetOutput::from(&XtreamTargetOutputDto::default()))
    }

    fn m3u_output() -> TargetOutput { TargetOutput::M3u(M3uTargetOutput::from(&M3uTargetOutputDto::default())) }

    fn xtream_item(
        virtual_id: u32,
        cluster: XtreamCluster,
        item_type: PlaylistItemType,
        group: &str,
        name: &str,
        logo: &str,
        props: Option<StreamProperties>,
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
            epg_channel_id: None,
            xtream_cluster: cluster,
            additional_properties: props,
            item_type,
            category_id: 1,
            input_name: "in1".intern(),
            channel_no: 0,
            source_ordinal: virtual_id,
            input_stream_id: virtual_id.to_string().intern(),
            upstream_user_agent: None,
            input_url: "".intern(),
        }
    }

    fn m3u_item(virtual_id: u32, item_type: PlaylistItemType, group: &str, name: &str, logo: &str) -> M3uPlaylistItem {
        M3uPlaylistItem {
            virtual_id: VirtualId::new(virtual_id),
            provider_id: virtual_id.to_string().intern(),
            name: name.intern(),
            chno: 0,
            logo: logo.intern(),
            logo_small: "".intern(),
            group: group.intern(),
            title: name.intern(),
            parent_code: "".intern(),
            audio_track: "".intern(),
            time_shift: "".intern(),
            rec: "".intern(),
            url: format!("http://provider/{virtual_id}.ts").intern(),
            epg_channel_id: None,
            input_name: "in1".intern(),
            item_type,
            t_stream_url: "".intern(),
            t_resource_url: None,
            t_catchup_source: None,
            t_catchup_mode: None,
            source_ordinal: virtual_id,
            additional_properties: None,
            input_stream_id: virtual_id.to_string().intern(),
            upstream_user_agent: None,
            input_url: "".intern(),
        }
    }

    fn store_xtream(config: &Config, target: &str, cluster: XtreamCluster, items: Vec<XtreamPlaylistItem>) {
        let storage = xtream_get_storage_path(config, target).unwrap();
        let path = xtream_get_file_path(&storage, cluster);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut tree = BPlusTree::new();
        for item in items {
            tree.insert(item.virtual_id.get(), item);
        }
        tree.store_with_index(&path, |item| item.source_ordinal).unwrap();
    }

    fn store_id_mapping(config: &Config, target: &str, records: Vec<VirtualIdRecord>) {
        let target_path = get_target_storage_path(config, target).unwrap();
        let mapping_path = get_target_id_mapping_file(&target_path);
        std::fs::create_dir_all(mapping_path.parent().unwrap()).unwrap();
        let mut tree = BPlusTree::new();
        for record in records {
            tree.insert(record.virtual_id.get(), record);
        }
        tree.store(&mapping_path).unwrap();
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

    async fn call_body(
        app: &Router,
        method: Method,
        uri: &str,
        token: &str,
        body: &str,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = to_bytes(res.into_body(), 1024 * 1024).await.unwrap().to_vec();
        (status, headers, bytes)
    }

    #[tokio::test]
    async fn favourites_put_delete_idempotency_order_paging_and_filtering() {
        let target = make_target("main", 1, vec![xtream_output()], false);
        let users = vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![
                user_dto("alice", true, true, Some(r#"Group != "Hidden""#), None),
                user_dto("no_vod", true, true, None, Some(ClusterFlags::Live | ClusterFlags::Series)),
            ],
        }];
        let env = setup_env(vec![target], users);
        let cfg = env.app_state.app_config.config.load_full();

        store_xtream(
            &cfg,
            "main",
            XtreamCluster::Live,
            vec![
                xtream_item(
                    10,
                    XtreamCluster::Live,
                    PlaylistItemType::Live,
                    "News",
                    "Live 10",
                    "http://cdn.example/l10.png",
                    None,
                ),
                xtream_item(11, XtreamCluster::Live, PlaylistItemType::Live, "Hidden", "Hidden Live", "", None),
            ],
        );
        store_xtream(
            &cfg,
            "main",
            XtreamCluster::Video,
            vec![
                xtream_item(
                    20,
                    XtreamCluster::Video,
                    PlaylistItemType::Video,
                    "Action",
                    "Movie 20",
                    "http://cdn.example/m20.png",
                    None,
                ),
                xtream_item(21, XtreamCluster::Video, PlaylistItemType::Video, "Hidden", "Hidden Movie", "", None),
            ],
        );
        store_xtream(
            &cfg,
            "main",
            XtreamCluster::Series,
            vec![
                xtream_item(30, XtreamCluster::Series, PlaylistItemType::SeriesInfo, "Drama", "Series 30", "", None),
                xtream_item(31, XtreamCluster::Series, PlaylistItemType::Series, "Drama", "Episode 31", "", None),
            ],
        );

        let app = router(&env.app_state);
        let alice = create_jwt_api_user(&env.web_auth, "alice", UserId::api("alice")).unwrap();
        let no_vod = create_jwt_api_user(&env.web_auth, "no_vod", UserId::api("no_vod")).unwrap();

        // Hidden item, nonexistent item, and wrong-kind item all answer 404 identically
        for uri in [
            "/api/v1/me/shelf/favourites/live/11",
            "/api/v1/me/shelf/favourites/live/999",
            "/api/v1/me/shelf/favourites/live/20",
            "/api/v1/me/shelf/favourites/live/30",
            "/api/v1/me/shelf/favourites/series/31",
            "/api/v1/me/shelf/favourites/movie/21",
        ] {
            let (st, _, body) = call(&app, Method::PUT, uri, &alice).await;
            assert_eq!(st, StatusCode::NOT_FOUND, "{uri}");
            let err: UserLiveErrorDto = serde_json::from_slice(&body).unwrap();
            assert_eq!(err.error, "not_found");
        }

        // Missing cluster right answers 404 on PUT movie
        let (st, _, body) = call(&app, Method::PUT, "/api/v1/me/shelf/favourites/movie/20", &no_vod).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert_eq!(serde_json::from_slice::<UserLiveErrorDto>(&body).unwrap().error, "not_found");

        // Seed 5 favourites for alice with distinct timestamps: 3 visible, 2 hidden/gone interleaved
        let fav_path = favourites_path(env.dir.path(), "alice").unwrap();
        let locks = &env.app_state.app_config.file_locks;
        add_favourite(&fav_path, locks, PlayerFavouriteKind::Live, 10, 100, || true).await.unwrap();
        add_favourite(&fav_path, locks, PlayerFavouriteKind::Live, 11, 200, || true).await.unwrap(); // hidden
        add_favourite(&fav_path, locks, PlayerFavouriteKind::Movie, 20, 300, || true).await.unwrap();
        add_favourite(&fav_path, locks, PlayerFavouriteKind::Movie, 999, 400, || true).await.unwrap(); // gone
        add_favourite(&fav_path, locks, PlayerFavouriteKind::Series, 30, 500, || true).await.unwrap();

        // Idempotent PUT preserves added_at (100)
        let (st_put, _, _) = call(&app, Method::PUT, "/api/v1/me/shelf/favourites/live/10", &alice).await;
        assert_eq!(st_put, StatusCode::NO_CONTENT);

        // Paging limit=2 through to end without gaps or doubles; hidden/gone entries skipped but stay stored
        let (s1, h1, b1) = call(&app, Method::GET, "/api/v1/me/shelf/favourites?offset=0&limit=2", &alice).await;
        assert_eq!(s1, StatusCode::OK);
        assert_eq!(h1.get(header::CACHE_CONTROL).unwrap(), "private, no-store");
        let p1: PlayerFavouritesPageDto = serde_json::from_slice(&b1).unwrap();
        assert_eq!(
            p1.items.iter().map(|i| (i.kind, i.virtual_id, i.added_at)).collect::<Vec<_>>(),
            vec![(PlayerFavouriteKind::Series, 30, 500), (PlayerFavouriteKind::Movie, 20, 300),]
        );
        assert_eq!(p1.next_offset, Some(2));
        assert!(p1.items[1].logo.starts_with("/api/v1/playlist/resource/"));
        assert!(!p1.items[1].logo.contains("cdn.example"));

        let (s2, _, b2) = call(&app, Method::GET, "/api/v1/me/shelf/favourites?offset=2&limit=2", &alice).await;
        assert_eq!(s2, StatusCode::OK);
        let p2: PlayerFavouritesPageDto = serde_json::from_slice(&b2).unwrap();
        assert_eq!(
            p2.items.iter().map(|i| (i.kind, i.virtual_id, i.added_at)).collect::<Vec<_>>(),
            vec![(PlayerFavouriteKind::Live, 10, 100)]
        );
        assert_eq!(p2.next_offset, None);

        // Filter by kind=movie
        let (sm, _, bm) = call(&app, Method::GET, "/api/v1/me/shelf/favourites?kind=movie", &alice).await;
        assert_eq!(sm, StatusCode::OK);
        let pm: PlayerFavouritesPageDto = serde_json::from_slice(&bm).unwrap();
        assert_eq!(pm.items.len(), 1);
        assert_eq!(pm.items[0].virtual_id, 20);
        assert_eq!(pm.next_offset, None);

        // Hidden/gone entries stayed stored in file
        assert_eq!(list_favourites(&fav_path, locks, None).await.unwrap().len(), 5);

        // DELETE succeeds for absent, hidden, and visible items
        for uri in [
            "/api/v1/me/shelf/favourites/live/888",
            "/api/v1/me/shelf/favourites/live/11",
            "/api/v1/me/shelf/favourites/movie/20",
        ] {
            let (sd, _, _) = call(&app, Method::DELETE, uri, &alice).await;
            assert_eq!(sd, StatusCode::NO_CONTENT, "{uri}");
        }
        assert_eq!(list_favourites(&fav_path, locks, None).await.unwrap().len(), 3);

        // HEAD changes no state
        let (sh, _, bh) = call(&app, Method::HEAD, "/api/v1/me/shelf/favourites", &alice).await;
        assert_eq!(sh, StatusCode::OK);
        assert_eq!(bh, Vec::<u8>::new());
    }

    #[tokio::test]
    async fn favourites_409_at_1000_entries() {
        let target = make_target("main", 1, vec![xtream_output()], false);
        let users = vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![user_dto("alice", true, true, None, None)],
        }];
        let env = setup_env(vec![target], users);
        let cfg = env.app_state.app_config.config.load_full();
        store_xtream(
            &cfg,
            "main",
            XtreamCluster::Live,
            vec![
                xtream_item(1, XtreamCluster::Live, PlaylistItemType::Live, "News", "Ch 1", "", None),
                xtream_item(2000, XtreamCluster::Live, PlaylistItemType::Live, "News", "Ch 2000", "", None),
            ],
        );

        let fav_path = favourites_path(env.dir.path(), "alice").unwrap();
        std::fs::create_dir_all(fav_path.parent().unwrap()).unwrap();
        let initial: Vec<tuliprox_repository::player_favourites_repository::FavouriteEntry> = (1..=1000)
            .map(|id| tuliprox_repository::player_favourites_repository::FavouriteEntry {
                kind: PlayerFavouriteKind::Live,
                virtual_id: id,
                added_at: u64::from(id),
            })
            .collect();
        std::fs::write(&fav_path, serde_json::to_vec(&initial).unwrap()).unwrap();

        let app = router(&env.app_state);
        let alice = create_jwt_api_user(&env.web_auth, "alice", UserId::api("alice")).unwrap();

        let (st_conflict, _, body) = call(&app, Method::PUT, "/api/v1/me/shelf/favourites/live/2000", &alice).await;
        assert_eq!(st_conflict, StatusCode::CONFLICT);
        assert_eq!(serde_json::from_slice::<UserLiveErrorDto>(&body).unwrap().error, "too_many_favourites");

        // Re-adding an existing favourite at 1000 still answers 204
        let (st_ok, _, _) = call(&app, Method::PUT, "/api/v1/me/shelf/favourites/live/1", &alice).await;
        assert_eq!(st_ok, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn teams_gate_validation_isolation_update_and_delete() {
        let target = make_target("main", 1, vec![xtream_output()], false);
        let users = vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![
                user_dto("alice", true, true, None, None),
                user_dto("bob", true, true, None, None),
                user_dto("no_player", false, true, None, None),
            ],
        }];
        let env = setup_env(vec![target], users);
        let app = router(&env.app_state);
        let alice = create_jwt_api_user(&env.web_auth, "alice", UserId::api("alice")).unwrap();
        let bob = create_jwt_api_user(&env.web_auth, "bob", UserId::api("bob")).unwrap();
        let no_player = create_jwt_api_user(&env.web_auth, "no_player", UserId::api("no_player")).unwrap();
        let kc = PlayerTeamDto {
            id: "espn:football:12".to_string(),
            name: "Kansas City Chiefs".to_string(),
            league: "nfl".to_string(),
        };

        // Gate: without `web_player` every team route answers 403.
        for (method, uri) in [
            (Method::GET, "/api/v1/me/shelf/teams".to_string()),
            (Method::DELETE, "/api/v1/me/shelf/teams/espn:football:12".to_string()),
        ] {
            let (st, _, body) = call(&app, method, &uri, &no_player).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(serde_json::from_slice::<UserLiveErrorDto>(&body).unwrap().error, "feature_disabled");
        }
        let (st, _, body) = call_body(
            &app,
            Method::PUT,
            "/api/v1/me/shelf/teams/espn:football:12",
            &no_player,
            r#"{"name":"X","league":"nfl"}"#,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert_eq!(serde_json::from_slice::<UserLiveErrorDto>(&body).unwrap().error, "feature_disabled");

        // Bad ids answer 400 `invalid_team` on PUT and DELETE.
        let long_id = "a".repeat(129);
        for uri in [
            "/api/v1/me/shelf/teams/bad%20id".to_string(),
            "/api/v1/me/shelf/teams/bad!id".to_string(),
            format!("/api/v1/me/shelf/teams/{long_id}"),
        ] {
            let (st, _, body) = call_body(&app, Method::PUT, &uri, &alice, r#"{"name":"X","league":"nfl"}"#).await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(serde_json::from_slice::<UserLiveErrorDto>(&body).unwrap().error, "invalid_team");
            let (sd, _, bodyd) = call(&app, Method::DELETE, &uri, &alice).await;
            assert_eq!(sd, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(serde_json::from_slice::<UserLiveErrorDto>(&bodyd).unwrap().error, "invalid_team");
        }

        // Bad bodies answer 400 `invalid_team`.
        let bodies = [
            r#"{"name":"","league":"nfl"}"#.to_string(),
            r#"{"name":"   ","league":"nfl"}"#.to_string(),
            format!(r#"{{"name":"{}","league":"nfl"}}"#, "a".repeat(129)),
            format!(r#"{{"name":"X","league":"{}"}}"#, "l".repeat(65)),
            r#"{"name":"X","league":""}"#.to_string(),
            r#"{"name":"Bad\u0001Name","league":"nfl"}"#.to_string(),
            r#"{"name":"X","league":"n\nfl"}"#.to_string(),
            r#"{"name":"X"}"#.to_string(),
            r#"{"name":"X","league":"#.to_string(),
            r#"{"name":42,"league":"nfl"}"#.to_string(),
            "not json".to_string(),
        ];
        for body_text in &bodies {
            let (st, _, body) =
                call_body(&app, Method::PUT, "/api/v1/me/shelf/teams/espn:football:12", &alice, body_text).await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{body_text}");
            assert_eq!(serde_json::from_slice::<UserLiveErrorDto>(&body).unwrap().error, "invalid_team");
        }

        // Boundary lengths (128 name chars, 64 league chars) are accepted.
        let boundary = format!(r#"{{"name":"{}","league":"{}"}}"#, "a".repeat(128), "l".repeat(64));
        let (sb, _, _) =
            call_body(&app, Method::PUT, "/api/v1/me/shelf/teams/espn:football:99", &alice, &boundary).await;
        assert_eq!(sb, StatusCode::NO_CONTENT);
        let (sd, _, _) = call(&app, Method::DELETE, "/api/v1/me/shelf/teams/espn:football:99", &alice).await;
        assert_eq!(sd, StatusCode::NO_CONTENT);

        // Alice stores one team; name and league are stored trimmed.
        let (sp, _, _) = call_body(
            &app,
            Method::PUT,
            "/api/v1/me/shelf/teams/espn:football:12",
            &alice,
            r#"{"name":"  Kansas City Chiefs  ","league":" nfl "}"#,
        )
        .await;
        assert_eq!(sp, StatusCode::NO_CONTENT);
        let (sg, hg, bg) = call(&app, Method::GET, "/api/v1/me/shelf/teams", &alice).await;
        assert_eq!(sg, StatusCode::OK);
        assert_eq!(hg.get(header::CACHE_CONTROL).unwrap(), "private, no-store");
        assert_eq!(serde_json::from_slice::<Vec<PlayerTeamDto>>(&bg).unwrap(), vec![kc.clone()]);

        // Bob sees none of Alice's teams and stores his own under the same id.
        let (sb2, _, bb2) = call(&app, Method::GET, "/api/v1/me/shelf/teams", &bob).await;
        assert_eq!(sb2, StatusCode::OK);
        assert_eq!(serde_json::from_slice::<Vec<PlayerTeamDto>>(&bb2).unwrap(), Vec::new());
        let bob_team = PlayerTeamDto {
            id: "espn:football:12".to_string(),
            name: "Bob Lions".to_string(),
            league: "nfl".to_string(),
        };
        let (spb, _, _) = call_body(
            &app,
            Method::PUT,
            "/api/v1/me/shelf/teams/espn:football:12",
            &bob,
            r#"{"name":"Bob Lions","league":"nfl"}"#,
        )
        .await;
        assert_eq!(spb, StatusCode::NO_CONTENT);
        let (_, _, bb3) = call(&app, Method::GET, "/api/v1/me/shelf/teams", &bob).await;
        assert_eq!(serde_json::from_slice::<Vec<PlayerTeamDto>>(&bb3).unwrap(), vec![bob_team]);
        let (_, _, bg2) = call(&app, Method::GET, "/api/v1/me/shelf/teams", &alice).await;
        assert_eq!(serde_json::from_slice::<Vec<PlayerTeamDto>>(&bg2).unwrap(), vec![kc.clone()], "isolated per user");

        // Idempotent re-PUT keeps one entry; a changed name updates it.
        let (sr, _, _) = call_body(
            &app,
            Method::PUT,
            "/api/v1/me/shelf/teams/espn:football:12",
            &alice,
            r#"{"name":"Kansas City Chiefs","league":"nfl"}"#,
        )
        .await;
        assert_eq!(sr, StatusCode::NO_CONTENT);
        let (_, _, br) = call(&app, Method::GET, "/api/v1/me/shelf/teams", &alice).await;
        assert_eq!(serde_json::from_slice::<Vec<PlayerTeamDto>>(&br).unwrap(), vec![kc.clone()]);
        let (su, _, _) = call_body(
            &app,
            Method::PUT,
            "/api/v1/me/shelf/teams/espn:football:12",
            &alice,
            r#"{"name":"KC Chiefs","league":"nfl"}"#,
        )
        .await;
        assert_eq!(su, StatusCode::NO_CONTENT);
        let kc_new = PlayerTeamDto { name: "KC Chiefs".to_string(), ..kc };
        let (_, _, bu) = call(&app, Method::GET, "/api/v1/me/shelf/teams", &alice).await;
        assert_eq!(serde_json::from_slice::<Vec<PlayerTeamDto>>(&bu).unwrap(), vec![kc_new]);

        // DELETE of an unknown team is 204; HEAD changes no state.
        let (sud, _, _) = call(&app, Method::DELETE, "/api/v1/me/shelf/teams/espn:football:99", &alice).await;
        assert_eq!(sud, StatusCode::NO_CONTENT);
        let (sh, _, bh) = call(&app, Method::HEAD, "/api/v1/me/shelf/teams", &bob).await;
        assert_eq!(sh, StatusCode::OK);
        assert_eq!(bh, Vec::<u8>::new());
        let (_, _, bb4) = call(&app, Method::GET, "/api/v1/me/shelf/teams", &bob).await;
        assert_eq!(serde_json::from_slice::<Vec<PlayerTeamDto>>(&bb4).unwrap().len(), 1);

        let (sdel, _, _) = call(&app, Method::DELETE, "/api/v1/me/shelf/teams/espn:football:12", &alice).await;
        assert_eq!(sdel, StatusCode::NO_CONTENT);
        let (_, _, bdel) = call(&app, Method::GET, "/api/v1/me/shelf/teams", &alice).await;
        assert_eq!(serde_json::from_slice::<Vec<PlayerTeamDto>>(&bdel).unwrap(), Vec::new());
    }

    #[tokio::test]
    async fn teams_409_at_100_entries() {
        let target = make_target("main", 1, vec![xtream_output()], false);
        let users = vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![user_dto("alice", true, true, None, None)],
        }];
        let env = setup_env(vec![target], users);
        let teams_path = tuliprox_repository::player_teams_repository::teams_path(env.dir.path(), "alice").unwrap();
        std::fs::create_dir_all(teams_path.parent().unwrap()).unwrap();
        let initial: Vec<tuliprox_repository::player_teams_repository::FavouriteTeamEntry> = (1..=100u64)
            .map(|i| tuliprox_repository::player_teams_repository::FavouriteTeamEntry {
                id: format!("team-{i}"),
                name: format!("Team {i}"),
                league: "nfl".to_string(),
                added_at: i,
            })
            .collect();
        std::fs::write(&teams_path, serde_json::to_vec(&initial).unwrap()).unwrap();

        let app = router(&env.app_state);
        let alice = create_jwt_api_user(&env.web_auth, "alice", UserId::api("alice")).unwrap();

        let (st_conflict, _, body) = call_body(
            &app,
            Method::PUT,
            "/api/v1/me/shelf/teams/team-101",
            &alice,
            r#"{"name":"Team 101","league":"nfl"}"#,
        )
        .await;
        assert_eq!(st_conflict, StatusCode::CONFLICT);
        assert_eq!(serde_json::from_slice::<UserLiveErrorDto>(&body).unwrap().error, "too_many_teams");

        // Re-adding and updating a known team at 100 still answers 204.
        let (st_ok, _, _) = call_body(
            &app,
            Method::PUT,
            "/api/v1/me/shelf/teams/team-1",
            &alice,
            r#"{"name":"Team 1","league":"nfl"}"#,
        )
        .await;
        assert_eq!(st_ok, StatusCode::NO_CONTENT);
        let (st_up, _, _) = call_body(
            &app,
            Method::PUT,
            "/api/v1/me/shelf/teams/team-1",
            &alice,
            r#"{"name":"Team One","league":"nfl"}"#,
        )
        .await;
        assert_eq!(st_up, StatusCode::NO_CONTENT);
        let (_, _, body) = call(&app, Method::GET, "/api/v1/me/shelf/teams", &alice).await;
        let items: Vec<PlayerTeamDto> = serde_json::from_slice(&body).unwrap();
        assert_eq!(items.len(), 100);
        assert_eq!(items.iter().find(|t| t.id == "team-1").map(|t| t.name.as_str()), Some("Team One"));
    }

    #[tokio::test]
    async fn continue_watching_xtream_filters_order_episodes_and_gates() {
        let target = make_target("main", 1, vec![xtream_output()], false);
        let users = vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![
                user_dto("alice", true, true, Some(r#"Group != "Hidden""#), None),
                user_dto("no_prog", true, false, None, None),
                user_dto("no_series", true, true, None, Some(ClusterFlags::Vod)),
            ],
        }];
        let env = setup_env(vec![target], users);
        let cfg = env.app_state.app_config.config.load_full();

        store_xtream(
            &cfg,
            "main",
            XtreamCluster::Video,
            vec![
                xtream_item(
                    100,
                    XtreamCluster::Video,
                    PlaylistItemType::Video,
                    "Movies",
                    "Movie 100",
                    "http://cdn.example/m100.png",
                    None,
                ),
                xtream_item(101, XtreamCluster::Video, PlaylistItemType::Video, "Hidden", "Hidden Movie", "", None),
                xtream_item(102, XtreamCluster::Video, PlaylistItemType::Video, "Movies", "Finished Movie", "", None),
            ],
        );
        let series_props = StreamProperties::Series(Box::new(SeriesStreamProperties {
            name: "Show A".intern(),
            details: Some(SeriesStreamDetailProperties::new(
                None,
                Vec::new(),
                Some(vec![SeriesStreamDetailEpisodeProperties {
                    id: 201,
                    title: "S01E01 - Pilot".intern(),
                    movie_image: "http://cdn.example/ep201.png".intern(),
                    ..Default::default()
                }]),
            )),
            ..Default::default()
        }));
        store_xtream(
            &cfg,
            "main",
            XtreamCluster::Series,
            vec![xtream_item(
                200,
                XtreamCluster::Series,
                PlaylistItemType::SeriesInfo,
                "Drama",
                "Show A",
                "",
                Some(series_props),
            )],
        );
        store_id_mapping(
            &cfg,
            "main",
            vec![VirtualIdRecord::new(
                201,
                VirtualId::new(201),
                PlaylistItemType::Series,
                VirtualId::new(200),
                UUIDType::default(),
            )],
        );

        let locks = &env.app_state.app_config.file_locks;
        let alice_prog = watch_progress_path(env.dir.path(), "alice").unwrap();
        // Recording (skipped), finished movie (skipped), hidden movie (skipped), visible movie (ts 1000), episode (ts 2000)
        update_progress(
            &alice_prog,
            locks,
            WatchProgressKind::Recording,
            50,
            WatchProgressUpdateDto {
                position_secs: 10,
                duration_secs: Some(100),
                watched: Some(false),
                series_id: None,
                age_secs: None,
            },
            3000,
            || true,
        )
        .await
        .unwrap();
        update_progress(
            &alice_prog,
            locks,
            WatchProgressKind::Movie,
            102,
            WatchProgressUpdateDto {
                position_secs: 95,
                duration_secs: Some(100),
                watched: Some(true),
                series_id: None,
                age_secs: None,
            },
            2500,
            || true,
        )
        .await
        .unwrap();
        update_progress(
            &alice_prog,
            locks,
            WatchProgressKind::Movie,
            101,
            WatchProgressUpdateDto {
                position_secs: 10,
                duration_secs: Some(100),
                watched: Some(false),
                series_id: None,
                age_secs: None,
            },
            2400,
            || true,
        )
        .await
        .unwrap();
        update_progress(
            &alice_prog,
            locks,
            WatchProgressKind::Movie,
            100,
            WatchProgressUpdateDto {
                position_secs: 45,
                duration_secs: Some(120),
                watched: Some(false),
                series_id: None,
                age_secs: None,
            },
            1000,
            || true,
        )
        .await
        .unwrap();
        update_progress(
            &alice_prog,
            locks,
            WatchProgressKind::Episode,
            201,
            WatchProgressUpdateDto {
                position_secs: 300,
                duration_secs: Some(2400),
                watched: Some(false),
                series_id: None,
                age_secs: None,
            },
            2000,
            || true,
        )
        .await
        .unwrap();

        let no_series_prog = watch_progress_path(env.dir.path(), "no_series").unwrap();
        update_progress(
            &no_series_prog,
            locks,
            WatchProgressKind::Episode,
            201,
            WatchProgressUpdateDto {
                position_secs: 300,
                duration_secs: Some(2400),
                watched: Some(false),
                series_id: None,
                age_secs: None,
            },
            2000,
            || true,
        )
        .await
        .unwrap();

        let app = router(&env.app_state);
        let alice = create_jwt_api_user(&env.web_auth, "alice", UserId::api("alice")).unwrap();
        let no_prog = create_jwt_api_user(&env.web_auth, "no_prog", UserId::api("no_prog")).unwrap();
        let no_series = create_jwt_api_user(&env.web_auth, "no_series", UserId::api("no_series")).unwrap();

        // watch_progress off -> 403
        let (sf, _, bf) = call(&app, Method::GET, "/api/v1/me/shelf/continue", &no_prog).await;
        assert_eq!(sf, StatusCode::FORBIDDEN);
        assert_eq!(serde_json::from_slice::<UserLiveErrorDto>(&bf).unwrap().error, "feature_disabled");

        // Missing Series cluster right omits episode
        let (sns, _, bns) = call(&app, Method::GET, "/api/v1/me/shelf/continue", &no_series).await;
        assert_eq!(sns, StatusCode::OK);
        assert_eq!(serde_json::from_slice::<Vec<ContinueWatchingItemDto>>(&bns).unwrap(), Vec::new());

        // Alice gets episode (201) then movie (100)
        let (st, _, body) = call(&app, Method::GET, "/api/v1/me/shelf/continue?limit=999", &alice).await;
        assert_eq!(st, StatusCode::OK);
        let items: Vec<ContinueWatchingItemDto> = serde_json::from_slice(&body).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].kind, WatchProgressKind::Episode);
        assert_eq!(items[0].virtual_id, 201);
        assert_eq!(items[0].name, "S01E01 - Pilot");
        assert_eq!(items[0].group, "Drama");
        assert_eq!(items[0].series_virtual_id, Some(200));
        assert!(items[0].logo.starts_with("/api/v1/playlist/resource/"));
        assert_eq!(items[1].kind, WatchProgressKind::Movie);
        assert_eq!(items[1].virtual_id, 100);
        assert_eq!(items[1].series_virtual_id, None);
        assert_eq!(items[1].position_secs, 45);
        assert_eq!(items[1].duration_secs, Some(120));

        // limit=1 returns only newest
        let (sl, _, bl) = call(&app, Method::GET, "/api/v1/me/shelf/continue?limit=1", &alice).await;
        assert_eq!(sl, StatusCode::OK);
        let one: Vec<ContinueWatchingItemDto> = serde_json::from_slice(&bl).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].virtual_id, 201);
    }

    fn series_with_episodes(virtual_id: u32, episodes: &[(u32, u32, u32)]) -> XtreamPlaylistItem {
        let episodes = episodes.iter().map(|&(id, season, episode_num)| SeriesStreamDetailEpisodeProperties {
            id,
            season,
            episode_num,
            title: format!("S{season}E{episode_num}").intern(),
            duration_secs: 2400,
            ..Default::default()
        });
        let details = SeriesStreamDetailProperties::new(None, Vec::new(), Some(episodes.collect()));
        let props =
            StreamProperties::Series(Box::new(SeriesStreamProperties { details: Some(details), ..Default::default() }));
        xtream_item(
            virtual_id,
            XtreamCluster::Series,
            PlaylistItemType::SeriesInfo,
            "Drama",
            "Show",
            "http://cdn.example/show.png",
            Some(props),
        )
    }

    /// Reports an episode of series 200 and returns `(id, position, next)` of the whole list.
    async fn after_episode(
        env: &ShelfTestEnv,
        app: &Router,
        token: &str,
        (episode, position_secs, watched): (u32, u32, bool),
        now: u64,
    ) -> Vec<(u32, u32, bool)> {
        update_progress(
            &watch_progress_path(env.dir.path(), "alice").unwrap(),
            &env.app_state.app_config.file_locks,
            WatchProgressKind::Episode,
            episode,
            WatchProgressUpdateDto {
                position_secs,
                duration_secs: Some(2400),
                watched: Some(watched),
                series_id: Some(200),
                age_secs: None,
            },
            now,
            || true,
        )
        .await
        .unwrap();
        let (status, _, body) = call(app, Method::GET, "/api/v1/me/shelf/continue", token).await;
        assert_eq!(status, StatusCode::OK);
        let items: Vec<ContinueWatchingItemDto> = serde_json::from_slice(&body).unwrap();
        items.iter().map(|item| (item.virtual_id, item.position_secs, item.next)).collect()
    }

    #[tokio::test]
    async fn only_wanted_titles_get_a_position() {
        for cached in [false, true] {
            let users = vec![TargetUserDto {
                target: "main".to_string(),
                credentials: vec![user_dto("alice", false, true, None, None)],
            }];
            let target = make_target("main", 1, vec![xtream_output()], cached);
            let env = setup_env(vec![target.clone()], users);
            let mut cfg = (*env.app_state.app_config.config.load_full()).clone();
            let movie =
                |id, group| xtream_item(id, XtreamCluster::Video, PlaylistItemType::Video, group, "Movie", "", None);
            store_xtream(&cfg, "main", XtreamCluster::Video, vec![movie(20, "Cinema"), movie(21, "Kids")]);
            // One episode is stored on its own as well, in a group of its own.
            let single =
                xtream_item(202, XtreamCluster::Series, PlaylistItemType::Series, "Shows", "Episode", "", None);
            let series = series_with_episodes(200, &[(201, 1, 1), (202, 1, 2)]);
            store_xtream(&cfg, "main", XtreamCluster::Series, vec![series, single]);
            let record = |id, item_type, parent| {
                VirtualIdRecord::new(id, VirtualId::new(id), item_type, VirtualId::new(parent), UUIDType::default())
            };
            store_id_mapping(
                &cfg,
                "main",
                vec![
                    record(20, PlaylistItemType::Video, 0),
                    record(21, PlaylistItemType::Video, 0),
                    record(200, PlaylistItemType::SeriesInfo, 0),
                    record(201, PlaylistItemType::Series, 200),
                    record(202, PlaylistItemType::Series, 200),
                ],
            );
            if cached {
                load_target_into_memory_cache(&env.app_state.app_config, &env.app_state.playlists, &target).await;
            }
            let app = router(&env.app_state);
            let alice = create_jwt_api_user(&env.web_auth, "alice", UserId::api("alice")).unwrap();

            // Which reports leave a record, for the group that is wanted.
            for (group, stored) in [
                ("Cinema", [true, false, false, false, false, false, true]),
                ("Drama", [false, false, true, true, true, true, true]),
                ("Shows", [false, false, false, false, false, false, true]),
                ("", [true; 7]),
            ] {
                cfg.web_player = Some(tuliprox_core::model::WebPlayerConfig {
                    progress_filter_text: (!group.is_empty()).then(|| format!("Group = \"{group}\"")),
                    ..Default::default()
                });
                let filters = cfg.compile_filters(None).unwrap();
                cfg.set_filters(filters);
                env.app_state.app_config.config.store(Arc::new(cfg.clone()));
                let reports = [
                    ("movie/20", ""),
                    ("movie/21", ""),
                    ("episode/201", ""),
                    ("episode/201", r#","series_id":200"#),
                    ("episode/202", ""),
                    ("episode/202", r#","series_id":200"#),
                    ("movie/999", ""),
                ];
                for ((title, series), stored) in reports.into_iter().zip(stored) {
                    let uri = format!("/api/v1/me/progress/{title}");
                    let request = Request::builder()
                        .method(Method::PUT)
                        .uri(&uri)
                        .header("Authorization", format!("Bearer {alice}"))
                        .header("Content-Type", "application/json")
                        .body(Body::from(format!(r#"{{"position_secs":60{series}}}"#)))
                        .unwrap();
                    let context = format!("{group:?} {title}{series} cached={cached}");
                    let answer = app.clone().oneshot(request).await.unwrap();
                    assert_eq!(answer.status(), StatusCode::NO_CONTENT, "{context}");
                    let (status, _, _) = call(&app, Method::GET, &uri, &alice).await;
                    assert_eq!(status, if stored { StatusCode::OK } else { StatusCode::NOT_FOUND }, "{context}");
                    call(&app, Method::DELETE, &uri, &alice).await;
                }
            }
        }
    }

    #[tokio::test]
    async fn a_series_goes_on_with_the_next_episode_without_the_web_player() { series_goes_on(false).await; }

    #[tokio::test]
    async fn a_series_goes_on_with_the_memory_cache() { series_goes_on(true).await; }

    async fn series_goes_on(cached: bool) {
        let users = vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![user_dto("alice", false, true, None, None)],
        }];
        let target = make_target("main", 1, vec![xtream_output()], cached);
        let env = setup_env(vec![target.clone()], users);
        let cfg = env.app_state.app_config.config.load_full();
        // Not in order, with a special and a gap in the numbers. Two episodes are stored on their
        // own as well, the way an update leaves them.
        let episodes = [(211, 2, 1), (290, 0, 1), (203, 1, 4), (201, 1, 1), (202, 1, 2)];
        let single =
            |id| xtream_item(id, XtreamCluster::Series, PlaylistItemType::Series, "Shows", "Episode", "", None);
        store_xtream(
            &cfg,
            "main",
            XtreamCluster::Series,
            vec![series_with_episodes(200, &episodes), single(201), single(211)],
        );
        let records = episodes.iter().map(|&(id, _, _)| {
            VirtualIdRecord::new(
                id,
                VirtualId::new(id),
                PlaylistItemType::Series,
                VirtualId::new(200),
                UUIDType::default(),
            )
        });
        store_id_mapping(&cfg, "main", records.collect());
        if cached {
            load_target_into_memory_cache(&env.app_state.app_config, &env.app_state.playlists, &target).await;
        }
        let app = router(&env.app_state);
        let alice = create_jwt_api_user(&env.web_auth, "alice", UserId::api("alice")).unwrap();

        assert_eq!(after_episode(&env, &app, &alice, (201, 600, false), 1000).await, [(201, 600, false)]);
        assert_eq!(after_episode(&env, &app, &alice, (201, 2400, true), 1001).await, [(202, 0, true)]);
        // Started, then the first one was watched again: the second one keeps its position.
        assert_eq!(after_episode(&env, &app, &alice, (202, 300, false), 1002).await, [(202, 300, false)]);
        assert_eq!(after_episode(&env, &app, &alice, (201, 2400, true), 1003).await, [(202, 300, false)]);
        // The one after it was watched already.
        assert_eq!(after_episode(&env, &app, &alice, (203, 2400, true), 1004).await, [(211, 0, true)]);
        assert_eq!(after_episode(&env, &app, &alice, (202, 2400, true), 1005).await, [(211, 0, true)]);
        // The last one ends the series, also with an episode that was never finished.
        assert_eq!(after_episode(&env, &app, &alice, (201, 700, false), 1006).await, [(201, 700, false)]);
        assert_eq!(after_episode(&env, &app, &alice, (211, 2400, true), 1007).await, []);
        // Nothing follows a special but another special.
        assert_eq!(after_episode(&env, &app, &alice, (290, 2400, true), 1008).await, []);

        // Only episodes decide about a series, and they do so without telling its id.
        let path = watch_progress_path(env.dir.path(), "alice").unwrap();
        delete_all_progress(&path, &env.app_state.app_config.file_locks).await.unwrap();
        assert_eq!(after_episode(&env, &app, &alice, (201, 700, false), 1009).await, [(201, 700, false)]);
        for (kind, item_id, series_id, now, expected) in
            [(WatchProgressKind::Movie, 20, Some(200), 1010, 1), (WatchProgressKind::Episode, 211, None, 1011, 0)]
        {
            let update = WatchProgressUpdateDto {
                position_secs: 2400,
                duration_secs: Some(2400),
                watched: Some(true),
                series_id,
                age_secs: None,
            };
            let locks = &env.app_state.app_config.file_locks;
            update_progress(&path, locks, kind, item_id, update, now, || true).await.unwrap();
            let (_, _, body) = call(&app, Method::GET, "/api/v1/me/shelf/continue", &alice).await;
            let items: Vec<ContinueWatchingItemDto> = serde_json::from_slice(&body).unwrap();
            assert_eq!(items.len(), expected, "{kind:?}");
        }

        let (favourites, _, _) = call(&app, Method::GET, "/api/v1/me/shelf/favourites", &alice).await;
        assert_eq!(favourites, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn m3u_only_and_memory_cache_and_directory_reload() {
        let m3u_target = make_target("m3u_only", 1, vec![m3u_output()], false);
        let mem_target = make_target("xtream_mem", 2, vec![xtream_output()], true);
        let users = vec![
            TargetUserDto {
                target: "m3u_only".to_string(),
                credentials: vec![user_dto("m3u_user", true, true, None, None)],
            },
            TargetUserDto {
                target: "xtream_mem".to_string(),
                credentials: vec![user_dto("mem_user", true, true, None, None)],
            },
        ];
        let env = setup_env(vec![m3u_target, mem_target.clone()], users);
        let cfg = env.app_state.app_config.config.load_full();

        store_m3u(
            &cfg,
            "m3u_only",
            vec![
                m3u_item(10, PlaylistItemType::Live, "News", "M3U Live", ""),
                m3u_item(20, PlaylistItemType::Video, "Cinema", "M3U Movie", ""),
                m3u_item(30, PlaylistItemType::SeriesInfo, "Shows", "M3U Series", ""),
                m3u_item(31, PlaylistItemType::Series, "Shows", "M3U Ep 1", ""),
            ],
        );
        store_xtream(
            &cfg,
            "xtream_mem",
            XtreamCluster::Live,
            vec![xtream_item(50, XtreamCluster::Live, PlaylistItemType::Live, "Sports", "Mem Live", "", None)],
        );
        load_target_into_memory_cache(&env.app_state.app_config, &env.app_state.playlists, &mem_target).await;

        let app = router(&env.app_state);
        let m3u_token = create_jwt_api_user(&env.web_auth, "m3u_user", UserId::api("m3u_user")).unwrap();
        let mem_token = create_jwt_api_user(&env.web_auth, "mem_user", UserId::api("mem_user")).unwrap();

        // M3U-only target favourites + continue
        for uri in [
            "/api/v1/me/shelf/favourites/live/10",
            "/api/v1/me/shelf/favourites/movie/20",
            "/api/v1/me/shelf/favourites/series/30",
        ] {
            let (st, _, _) = call(&app, Method::PUT, uri, &m3u_token).await;
            assert_eq!(st, StatusCode::NO_CONTENT, "{uri}");
        }
        let (sf, _, bf) = call(&app, Method::GET, "/api/v1/me/shelf/favourites", &m3u_token).await;
        assert_eq!(sf, StatusCode::OK);
        let page: PlayerFavouritesPageDto = serde_json::from_slice(&bf).unwrap();
        assert_eq!(page.items.len(), 3);

        let m3u_prog = watch_progress_path(env.dir.path(), "m3u_user").unwrap();
        update_progress(
            &m3u_prog,
            &env.app_state.app_config.file_locks,
            WatchProgressKind::Episode,
            31,
            WatchProgressUpdateDto {
                position_secs: 60,
                duration_secs: Some(600),
                watched: None,
                series_id: Some(30),
                age_secs: None,
            },
            1500,
            || true,
        )
        .await
        .unwrap();
        let (sc, _, bc) = call(&app, Method::GET, "/api/v1/me/shelf/continue", &m3u_token).await;
        assert_eq!(sc, StatusCode::OK);
        let cont: Vec<ContinueWatchingItemDto> = serde_json::from_slice(&bc).unwrap();
        assert_eq!(cont.len(), 1);
        assert_eq!(cont[0].virtual_id, 31);
        assert_eq!(cont[0].name, "M3U Ep 1");
        assert_eq!(cont[0].series_virtual_id, Some(30));

        // Xtream memory-cache target reads cached item
        let (sm_put, _, _) = call(&app, Method::PUT, "/api/v1/me/shelf/favourites/live/50", &mem_token).await;
        assert_eq!(sm_put, StatusCode::NO_CONTENT);
        let (sm_get, _, bm_get) = call(&app, Method::GET, "/api/v1/me/shelf/favourites", &mem_token).await;
        assert_eq!(sm_get, StatusCode::OK);
        let mem_page: PlayerFavouritesPageDto = serde_json::from_slice(&bm_get).unwrap();
        assert_eq!(mem_page.items.len(), 1);
        assert_eq!(mem_page.items[0].name, "Mem Live");

        // Directory change via config reload uses the new config_path
        let new_dir = TempDir::new().unwrap();
        {
            let mut paths = (**env.app_state.app_config.paths.load()).clone();
            paths.config_path = new_dir.path().to_string_lossy().into_owned();
            env.app_state.app_config.paths.store(Arc::new(paths));
        }
        let (s_after, _, b_after) = call(&app, Method::GET, "/api/v1/me/shelf/favourites", &mem_token).await;
        assert_eq!(s_after, StatusCode::OK);
        assert_eq!(serde_json::from_slice::<PlayerFavouritesPageDto>(&b_after).unwrap().items, Vec::new());
        let (s_put_new, _, _) = call(&app, Method::PUT, "/api/v1/me/shelf/favourites/live/50", &mem_token).await;
        assert_eq!(s_put_new, StatusCode::NO_CONTENT);
        assert!(favourites_path(new_dir.path(), "mem_user").unwrap().exists());
    }

    #[tokio::test]
    async fn auth_rights_and_parameter_validation() {
        let target = make_target("main", 1, vec![xtream_output()], false);
        let users = vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![
                user_dto("no_web", false, true, None, None),
                user_dto("no_progress", true, false, None, None),
                user_dto("ok", true, true, None, None),
            ],
        }];
        let env = setup_env(vec![target], users);
        let app = router(&env.app_state);
        let no_web = create_jwt_api_user(&env.web_auth, "no_web", UserId::api("no_web")).unwrap();
        let no_progress = create_jwt_api_user(&env.web_auth, "no_progress", UserId::api("no_progress")).unwrap();
        let ok = create_jwt_api_user(&env.web_auth, "ok", UserId::api("ok")).unwrap();

        for (method, uri, user) in [
            (Method::GET, "/api/v1/me/shelf/favourites", &no_web),
            (Method::PUT, "/api/v1/me/shelf/favourites/live/1", &no_web),
            (Method::DELETE, "/api/v1/me/shelf/favourites/live/1", &no_web),
            (Method::GET, "/api/v1/me/shelf/continue", &no_progress),
        ] {
            let (st, _, body) = call(&app, method, uri, user).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(serde_json::from_slice::<UserLiveErrorDto>(&body).unwrap().error, "feature_disabled");
        }

        for (method, uri, code) in [
            (Method::GET, "/api/v1/me/shelf/favourites?kind=episode", "invalid_kind"),
            (Method::GET, "/api/v1/me/shelf/favourites?offset=-1", "invalid_offset"),
            (Method::GET, "/api/v1/me/shelf/favourites?limit=0", "invalid_limit"),
            (Method::GET, "/api/v1/me/shelf/favourites?limit=abc", "invalid_limit"),
            (Method::PUT, "/api/v1/me/shelf/favourites/episode/1", "invalid_kind"),
            (Method::PUT, "/api/v1/me/shelf/favourites/live/0", "invalid_virtual_id"),
            (Method::PUT, "/api/v1/me/shelf/favourites/live/abc", "invalid_virtual_id"),
            (Method::DELETE, "/api/v1/me/shelf/favourites/bad/1", "invalid_kind"),
            (Method::DELETE, "/api/v1/me/shelf/favourites/live/0", "invalid_virtual_id"),
            (Method::GET, "/api/v1/me/shelf/continue?limit=0", "invalid_limit"),
            (Method::GET, "/api/v1/me/shelf/continue?limit=xyz", "invalid_limit"),
        ] {
            let (st, _, body) = call(&app, method, uri, &ok).await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(serde_json::from_slice::<UserLiveErrorDto>(&body).unwrap().error, code, "{uri}");
        }

        // Unauthenticated -> 401
        let req = Request::builder().method("GET").uri("/api/v1/me/shelf/favourites").body(Body::empty()).unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }
}
