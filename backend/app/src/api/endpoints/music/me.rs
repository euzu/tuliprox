//! Music API for the Web UI under `/api/v1/me/music/*`, plus the
//! bound-token media routes under `/api/v1/music/*`.
//!
//! The routes read the same per-target music view and the same
//! per-user music state as the Subsonic API, so a user only ever
//! sees the music of the user's own target. Lists are server-paged
//! with `offset` and `limit` (default 50, maximum 500); a limit of
//! 0 or a malformed number answers 400, a limit above 500 clamps to
//! 500. Errors answer `{ "error": "<code>" }` as JSON. Media URLs
//! carry the public subject handle `s` of the user music key plus
//! a token bound to that key and one track or cover id; the media
//! routes resolve the handle in one lookup, verify the token once,
//! recheck the user and the target visibility, then serve through
//! the Subsonic media paths.

use super::subsonic::{
    auth::SubsonicUser,
    browsing::{user_album_list_page, UserAlbumList},
    lyrics::{embedded_lyrics, sidecar_lrc},
    media,
    model::{album_id3, artist_id3, track_child_view_untagged},
    params::SubsonicParams,
    response::{SubsonicError, SubsonicErrorCode},
    user::{
        album_annotations, artist_annotations, delete_playlist as ss_delete_playlist, playlist_owner,
        scrobble as ss_scrobble, set_rating as ss_set_rating, star as ss_star, track_annotations, unstar as ss_unstar,
    },
    SubsonicRequest,
};
use crate::{
    api::{
        api_utils::{object_array_section, object_header_field, stream_json_or_bin_object_response, ObjectHeaderField},
        auth_middleware::{can_api_user_access, ApiUserAccess, ApiUserContext},
        endpoints::extract_accept_header::ExtractAcceptHeader,
        model::{
            ensure_comment_len, ensure_name_len, ensure_playlist_entries, ensure_playlist_room, ensure_queue_entries,
            music::import::{
                embed_url, parse_embed_page, parse_spotify_link, EmbedFetchError, HttpEmbedFetcher, ParseError,
                SpotifyEmbedFetcher, SpotifyTrack,
            },
            seeded_shuffle, web_playback_id, AppState, MusicView, PlaylistData, QueueData, SubsonicUserState,
            UserStateData, UserStateError, WebPlayAdmission, MAX_PLAYLIST_ENTRIES, MAX_PLAY_QUEUE_ENTRIES,
        },
    },
    auth::{
        create_bound_access_token, create_cover_access_token_with_scope, music_stream_ttl_secs, scope,
        verify_bound_access_token, Fingerprint,
    },
    repository::{
        evaluate_network_access, log_network_access_allowed_geoip_unavailable, log_network_access_denied,
        NetworkAccessDecision,
    },
};
use axum::{
    body::Body,
    extract::{rejection::JsonRejection, ConnectInfo, Extension, OriginalUri, Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::MethodFilter,
    Json, Router,
};
use shared::{
    model::{
        MusicAlbumDetailDto, MusicAlbumDto, MusicArtistDetailDto, MusicArtistDto, MusicErrorDto, MusicGenreDetailDto,
        MusicGenreDto, MusicHomeDto, MusicLyricsDto, MusicLyricsLineDto, MusicNowPlayingResponseDto, MusicPageDto,
        MusicPlaybackRefreshRequestDto, MusicPlaylistCreateRequestDto, MusicPlaylistDto, MusicPlaylistOp,
        MusicPlaylistOpsRequestDto, MusicQueueEntryDto, MusicQueueOp, MusicQueueOpsRequestDto,
        MusicQueueOpsResponseDto, MusicQueuePositionRequestDto, MusicQueuePositionResponseDto, MusicQueueSourceDto,
        MusicRadioStationDto, MusicRatingRequestDto, MusicScrobbleRequestDto, MusicScrobbleResponseDto, MusicSearchDto,
        MusicSpotifyImportRequestDto, MusicSpotifyImportResponseDto, MusicSpotifyMatchedDto, MusicSpotifyMissingDto,
        MusicStreamUrlDto, MusicTrackDto,
    },
    utils::sanitize_sensitive_info,
};
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::Arc,
    time::Instant,
};
use tuliprox_library::library::music_index::{
    AlbumListQuery, AlbumListType, MusicAlbum, MusicArtist, MusicGenre, MusicTrack, SearchQuery,
};

const DEFAULT_LIMIT: usize = 50;
/// Fixed Subsonic client name of the Web player. Its now
/// playing row rides under this name, separate from a REST
/// client that reports without a client name.
const WEB_PLAYER_CLIENT_NAME: &str = "tuliprox-web";
/// Most edits one ops batch may carry, for both queue and
/// playlist batches. A larger batch answers the limit error
/// before anything expands or applies.
const MAX_OPS_PER_BATCH: usize = 64;
/// Most expanded track ids one queue batch retains across all
/// its source expansions; identical sources share one expansion.
const MAX_RETAINED_SOURCE_IDS: usize = 2 * MAX_PLAY_QUEUE_ENTRIES;
/// Most expanded track ids one playlist batch retains across all
/// its source expansions.
const MAX_RETAINED_PLAYLIST_SOURCE_IDS: usize = 2 * MAX_PLAYLIST_ENTRIES;
const MAX_LIMIT: usize = 500;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const QUICK_PICKS_CAP: usize = 20;
const LISTEN_AGAIN_CAP: usize = 12;
const FORGOTTEN_CAP: usize = 20;
const RECENTLY_ADDED_CAP: usize = 12;
const HOME_GENRES_CAP: usize = 12;

type Params = HashMap<String, String>;

fn error_response(status: StatusCode, code: &str) -> Response {
    (status, Json(MusicErrorDto { error: code.to_string(), retry_after_secs: None })).into_response()
}

/// 429 answer carrying the wait in the body and the `Retry-After`
/// header, like the stream switch cooldown answers.
fn too_many_requests(retry_after_secs: u64) -> Response {
    let mut response = (
        StatusCode::TOO_MANY_REQUESTS,
        Json(MusicErrorDto { error: "rate_limited".to_string(), retry_after_secs: Some(retry_after_secs) }),
    )
        .into_response();
    response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(retry_after_secs));
    response
}

fn bad_request(code: &str) -> Response { error_response(StatusCode::BAD_REQUEST, code) }

fn not_found() -> Response { error_response(StatusCode::NOT_FOUND, "not_found") }

fn music_not_available() -> Response { error_response(StatusCode::NOT_FOUND, "music_not_available") }

/// The current unix time in milliseconds.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
}

/// Parses `offset` (default 0) and `limit` (default 50, maximum
/// 500). A limit of 0 or a malformed value answers 400.
#[allow(clippy::result_large_err)]
fn parse_paging(params: &Params) -> Result<(usize, usize), Response> {
    let offset = match params.get("offset") {
        Some(raw) => raw.parse::<usize>().map_err(|_| bad_request("invalid_offset"))?,
        None => 0,
    };
    let limit = match params.get("limit") {
        Some(raw) => {
            let parsed: usize = raw.parse().map_err(|_| bad_request("invalid_limit"))?;
            if parsed == 0 {
                return Err(bad_request("invalid_limit"));
            }
            parsed.min(MAX_LIMIT)
        }
        None => DEFAULT_LIMIT,
    };
    Ok((offset, limit))
}

/// Parses the artist albums page: `albums_offset` (default 0)
/// and `albums_limit` (default and maximum 500), independent of
/// the top-tracks page `offset` and `limit` carry.
#[allow(clippy::result_large_err)]
fn parse_albums_paging(params: &Params) -> Result<(usize, usize), Response> {
    let offset = match params.get("albums_offset") {
        Some(raw) => raw.parse::<usize>().map_err(|_| bad_request("invalid_offset"))?,
        None => 0,
    };
    let limit = match params.get("albums_limit") {
        Some(raw) => {
            let parsed: usize = raw.parse().map_err(|_| bad_request("invalid_limit"))?;
            if parsed == 0 {
                return Err(bad_request("invalid_limit"));
            }
            parsed.min(MAX_LIMIT)
        }
        None => MAX_LIMIT,
    };
    Ok((offset, limit))
}

/// Parses `sort` against the allowed values of one endpoint.
#[allow(clippy::result_large_err)]
fn parse_sort<'a>(params: &'a Params, allowed: &[&str], default: &'a str) -> Result<&'a str, Response> {
    match params.get("sort") {
        Some(raw) if allowed.contains(&raw.as_str()) => Ok(raw.as_str()),
        Some(_) => Err(bad_request("invalid_sort")),
        None => Ok(default),
    }
}

/// Parses the `seed` of a random album page. A missing seed mints
/// a fresh one that the answer carries back, so the next page asks
/// for the same shuffle; a malformed seed answers 400.
#[allow(clippy::result_large_err)]
fn parse_seed(params: &Params) -> Result<u64, Response> {
    match params.get("seed") {
        Some(raw) => raw.parse::<u64>().map_err(|_| bad_request("invalid_seed")),
        None => Ok(fastrand::u64(..)),
    }
}

/// One page slice of a full ordered list, with the pre-page total.
fn page_of<T: Clone + PartialEq>(items: &[T], offset: usize, limit: usize) -> MusicPageDto<T> {
    MusicPageDto { items: items.iter().skip(offset).take(limit).cloned().collect(), total: items.len(), seed: None }
}

/// The resolved music access of one request: the state key and
/// incarnation captured for the read, plus the target view. The
/// view travels with its index snapshot, so one answer never mixes
/// two snapshots.
pub(crate) struct MusicAccess {
    key: String,
    epoch: u64,
    pub view: Arc<MusicView>,
}

/// Whether the user may browse music: the `music` player feature
/// is on, the account carries a music id that no other account
/// shares, and the user's target has a visible music catalog.
pub(crate) async fn music_access(state: &AppState, api_user: &ApiUserContext) -> Option<MusicAccess> {
    if !api_user.user.player_features.music {
        return None;
    }
    let key = api_user.user.music_state_key()?;
    if state.subsonic_users.blocked_usernames_for_key(&key).is_some() {
        return None;
    }
    let epoch = state.subsonic_users.epoch(&key);
    let index = state.music_index.load();
    let view = state.music_view(&api_user.target.name, index).await;
    if view.is_empty() {
        return None;
    }
    Some(MusicAccess { key, epoch, view })
}

/// Whether music browsing is available to the user, for the
/// `capabilities.music` flag.
pub(crate) async fn music_available(state: &AppState, api_user: &ApiUserContext) -> bool {
    music_access(state, api_user).await.is_some()
}

#[allow(clippy::result_large_err)]
async fn resolve_access(state: &AppState, api_user: &ApiUserContext) -> Result<MusicAccess, Response> {
    music_access(state, api_user).await.ok_or_else(music_not_available)
}

/// Projects one answer out of the stored state inside the epoch
/// read, so the closure borrows the state and only the answer
/// clones out. A lost incarnation answers not available.
#[allow(clippy::result_large_err)]
async fn read_projection<T>(
    state: &AppState,
    access: &MusicAccess,
    project: impl FnOnce(&UserStateData) -> T,
) -> Result<T, Response> {
    match state.subsonic_users.read_if_epoch(&access.key, access.epoch, project).await {
        Ok(Some(value)) => Ok(value),
        Ok(None) | Err(UserStateError::Stale | UserStateError::Retired) => Err(music_not_available()),
        Err(err) => {
            log::warn!("music user state load failed: {err}");
            Err(error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"))
        }
    }
}

/// Issuer name of admin media tokens minted without web auth
/// (local setup mode), where no account exists to recheck.
const ADMIN_LOCAL_ISSUER: &str = "local";

/// The token subject of the admin music API for one target and
/// issuing web user. The media routes rebuild the same subject
/// from the `s` and `u` parameters, which carry the target name
/// and the issuer, then recheck that the issuer still holds the
/// admin read permission.
fn admin_music_subject(target_name: &str, issuer: &str) -> String { format!("admin-music:{target_name}:{issuer}") }

/// The issuing web username of one admin request, or the local
/// sentinel when the request carries no verified claims.
/// Authenticated issuers carry the `user:` kind prefix so an
/// account named `local` can never read as the local-mode issuer.
fn admin_issuer_name(claims: Option<&Extension<crate::api::auth_middleware::VerifiedClaims>>) -> String {
    claims.map_or_else(|| ADMIN_LOCAL_ISSUER.to_string(), |extension| format!("user:{}", extension.0 .0.username))
}

/// One resolved read access for the shared browse handlers: the
/// target view, the epoch access of a user request (absent for the
/// admin API, which projects over an empty state), the media token
/// subject and scope, and the cover minter.
struct MusicReadAccess {
    view: Arc<MusicView>,
    access: Option<MusicAccess>,
    empty: UserStateData,
    subject: String,
    stream_scope: &'static str,
    cover: CoverCtx,
}

#[allow(clippy::result_large_err)]
async fn user_read_access(state: &AppState, api_user: &ApiUserContext, uri: &Uri) -> Result<MusicReadAccess, Response> {
    let access = resolve_access(state, api_user).await?;
    let subject = access.key.clone();
    let cover = CoverCtx::new(state, &access, uri);
    let view = Arc::clone(&access.view);
    Ok(MusicReadAccess {
        view,
        access: Some(access),
        empty: UserStateData::default(),
        subject,
        stream_scope: scope::MUSIC_STREAM,
        cover,
    })
}

/// The admin read access of one target: the same view the user
/// routes build, without any user state. A target without visible
/// music answers 404; an empty catalog still serves empty lists.
#[allow(clippy::result_large_err)]
async fn admin_read_access(
    state: &AppState,
    target_name: &str,
    issuer: &str,
    uri: &Uri,
) -> Result<MusicReadAccess, Response> {
    if !state.app_config.target_has_music(target_name) {
        return Err(music_not_available());
    }
    let index = state.music_index.load();
    let view = state.music_view(target_name, index).await;
    let subject = admin_music_subject(target_name, issuer);
    let cover = CoverCtx::from_subject(
        state,
        &subject,
        target_name.to_string(),
        Some(issuer.to_string()),
        scope::ADMIN_MUSIC_COVER,
        uri,
    );
    Ok(MusicReadAccess {
        view,
        access: None,
        empty: UserStateData::default(),
        subject,
        stream_scope: scope::ADMIN_MUSIC_STREAM,
        cover,
    })
}

/// Projects one answer out of the state of a read access: inside
/// the epoch read for a user, over the empty state for the admin.
#[allow(clippy::result_large_err)]
async fn read_access_projection<T>(
    state: &AppState,
    access: &MusicReadAccess,
    project: impl FnOnce(&UserStateData) -> T,
) -> Result<T, Response> {
    match &access.access {
        Some(user_access) => read_projection(state, user_access, project).await,
        None => Ok(project(&access.empty)),
    }
}

fn forbidden() -> Response { error_response(StatusCode::FORBIDDEN, "forbidden") }

/// The media base path of one request: the part before the last
/// anchor in the request path plus the media mount of that API, so
/// minted URLs keep the server base path (for example a configured
/// `web_ui.path` that itself contains `/me/music`). The later
/// anchor wins, so a base path that contains the other API segment
/// never hijacks user URLs into the admin mount or back.
fn media_base_from_path(path: &str) -> String {
    let admin = path.rfind("/api/v1/admin/music/");
    let user = path.rfind("/api/v1/me/music");
    match (admin, user) {
        (Some(admin_pos), Some(user_pos)) if user_pos > admin_pos => {
            format!("{}/api/v1/music", &path[..user_pos])
        }
        (Some(admin_pos), _) => format!("{}/api/v1/admin-music", &path[..admin_pos]),
        (None, Some(user_pos)) => format!("{}/api/v1/music", &path[..user_pos]),
        (None, None) => "/api/v1/music".to_string(),
    }
}

/// Percent-encodes one path segment. Unreserved bytes stay literal.
fn encode_path_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(char::from(byte)),
            _ => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

fn encode_query_value(value: &str) -> String { url::form_urlencoded::byte_serialize(value.as_bytes()).collect() }

/// The values needed to mint cover URLs for one request: the token
/// secret, the token subject (the user music key, or the admin
/// target subject), its public subject handle, and the media base
/// of the request path. Minted URLs are memoized per cover id for
/// the request, so a page of tracks on one cover mints its token once.
struct CoverCtx {
    secret: [u8; 32],
    subject: String,
    subject_handle: String,
    /// Issuing username for admin cover URLs (`u` parameter);
    /// `None` on user URLs, which bind the music key instead.
    issuer_param: Option<String>,
    cover_scope: &'static str,
    media_base: String,
    minted: std::sync::Mutex<HashMap<String, String>>,
}

impl CoverCtx {
    fn new(state: &AppState, access: &MusicAccess, uri: &Uri) -> Self {
        Self::from_subject(
            state,
            &access.key,
            tuliprox_core::model::music_state_subject_handle(&access.key),
            None,
            scope::MUSIC_COVER,
            uri,
        )
    }

    fn from_subject(
        state: &AppState,
        subject: &str,
        subject_param: String,
        issuer_param: Option<String>,
        cover_scope: &'static str,
        uri: &Uri,
    ) -> Self {
        Self {
            secret: state.app_config.access_token_secret,
            subject: subject.to_string(),
            subject_handle: subject_param,
            issuer_param,
            cover_scope,
            media_base: media_base_from_path(uri.path()),
            minted: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Bucketed cover URL at size 300 for one cover id. The token
    /// binds only the subject and the cover id, never the size, so
    /// the UI picks other sizes by replacing `size`.
    fn cover_url(&self, cover_id: &str) -> String {
        let mut minted = self.minted.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(url) = minted.get(cover_id) {
            return url.clone();
        }
        let token = create_cover_access_token_with_scope(&self.secret, self.cover_scope, &self.subject, cover_id);
        let issuer = self
            .issuer_param
            .as_deref()
            .map_or_else(String::new, |issuer| format!("&u={}", encode_query_value(issuer)));
        let url = format!(
            "{}/cover/{}?s={}&size=300&token={}{}",
            self.media_base,
            encode_path_segment(cover_id),
            encode_query_value(&self.subject_handle),
            token,
            issuer
        );
        minted.insert(cover_id.to_string(), url.clone());
        url
    }

    fn url_for(&self, cover_id: Option<&str>) -> Option<String> { cover_id.map(|id| self.cover_url(id)) }
}

/// Subsonic handler parameters from ordered name and value pairs.
/// Repeated names keep their order, like the `/rest` query parsing.
fn subsonic_params(pairs: &[(&str, &str)]) -> SubsonicParams {
    let mut query = String::new();
    for (name, value) in pairs {
        if !query.is_empty() {
            query.push('&');
        }
        query.push_str(&encode_query_value(name));
        query.push('=');
        query.push_str(&encode_query_value(value));
    }
    SubsonicParams::from_query_and_body(Some(&query), None)
}

/// One Subsonic handler call of the requesting JWT user, built from
/// the same access snapshot as the browse reads. The write handlers
/// commit through the per-user store under this key and epoch.
fn jwt_subsonic_request(
    state: Arc<AppState>,
    access: &MusicAccess,
    api_user: &ApiUserContext,
    params: SubsonicParams,
) -> SubsonicRequest {
    let headers = HeaderMap::new();
    let fingerprint = Fingerprint::from_headers_and_addr(&headers, SocketAddr::from(([127, 0, 0, 1], 0)));
    SubsonicRequest {
        state,
        params,
        web_adapter: true,
        user: Some(SubsonicUser {
            username: api_user.user.username.clone(),
            credentials: Arc::clone(&api_user.user),
            target: Arc::clone(&api_user.target),
            key: access.key.clone(),
            epoch: access.epoch,
        }),
        index: access.view.index_arc(),
        view: Arc::clone(&access.view),
        headers,
        fingerprint,
        method: Method::GET,
    }
}

/// Answers one Subsonic handler error as a JSON API error: unknown
/// or invisible ids 404, a lost incarnation 403, bad parameters 400.
fn subsonic_error_response(err: SubsonicError) -> Response {
    let SubsonicError { code, message, internal, .. } = err;
    if internal {
        log::warn!("music user state write failed: {}", sanitize_sensitive_info(&message));
        error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
    } else if code == SubsonicErrorCode::NotFound.code() {
        not_found()
    } else if code == SubsonicErrorCode::Conflict.code() {
        error_response(StatusCode::CONFLICT, "queue_superseded")
    } else if code == SubsonicErrorCode::NotAuthorized.code() {
        forbidden()
    } else if code == SubsonicErrorCode::MissingParameter.code() {
        bad_request("missing_parameter")
    } else {
        log::warn!("music write handler rejected the request: {}", sanitize_sensitive_info(&message));
        bad_request("invalid_request")
    }
}

/// Answers one per-user store error like the Subsonic handlers: a
/// lost incarnation 403, a limit 400 with its message, other
/// failures 500 without internal detail.
fn store_error_response(err: UserStateError) -> Response {
    match err {
        UserStateError::NotFound => not_found(),
        UserStateError::Stale | UserStateError::Retired => forbidden(),
        UserStateError::Superseded => error_response(StatusCode::CONFLICT, "queue_superseded"),
        UserStateError::PlaylistSuperseded => error_response(StatusCode::CONFLICT, "playlist_superseded"),
        UserStateError::PositionSuperseded => error_response(StatusCode::CONFLICT, "position_superseded"),
        UserStateError::InvalidPosition => bad_request("invalid_position"),
        UserStateError::Limit(message) => bad_request(&message),
        UserStateError::Io(message) => {
            log::warn!("music user state write failed: {}", sanitize_sensitive_info(&message));
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        }
    }
}

/// One queue write conflict: the error code plus the stored
/// position version at the moment of the refusal, so the caller
/// can adopt it and retry instead of staying stuck on its own
/// newer acknowledgement after a restart.
fn queue_conflict_response(code: &str, position_version: Option<u64>) -> Response {
    match position_version {
        Some(version) => {
            (StatusCode::CONFLICT, Json(serde_json::json!({ "error": code, "position_version": version })))
                .into_response()
        }
        None => error_response(StatusCode::CONFLICT, code),
    }
}

/// Records the position version one queue write closure refused
/// against, for its conflict answer.
fn capture_position_version(captured: &Arc<std::sync::Mutex<Option<u64>>>, version: u64) {
    let mut slot = captured.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(version);
}

/// The position version one queue write closure captured, if any.
fn captured_position_version(captured: &Arc<std::sync::Mutex<Option<u64>>>) -> Option<u64> {
    *captured.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Track DTO from the shared Subsonic conversion, so album labels,
/// genre, artist and cover follow the view exactly like `/rest`.
fn track_dto(view: &MusicView, data: &UserStateData, track: &MusicTrack, ctx: &CoverCtx) -> MusicTrackDto {
    let child = track_child_view_untagged(view, track, Some(&track_annotations(data, track)));
    let cover_url = ctx.url_for(child.cover_art.as_deref());
    MusicTrackDto {
        id: child.id,
        title: child.title,
        artist: child.artist,
        album: child.album,
        album_id: child.album_id,
        artist_id: child.artist_id,
        duration_secs: child.duration,
        track_no: child.track,
        disc_no: child.disc_number,
        year: child.year,
        genre: child.genre,
        starred: child.starred.is_some(),
        rating: child.user_rating.unwrap_or(0),
        play_count: u64::try_from(child.play_count.unwrap_or(0)).unwrap_or(0),
        cover_id: child.cover_art,
        suffix: child.suffix,
        content_type: child.content_type,
        bitrate: child.bit_rate,
        cover_url,
    }
}

/// Album DTO from the shared Subsonic conversion over the view album.
fn album_dto(view: &MusicView, data: &UserStateData, album: &MusicAlbum, ctx: &CoverCtx) -> MusicAlbumDto {
    let converted = album_id3(view.index(), album, Some(&album_annotations(data, view.index(), album)));
    let cover_url = ctx.url_for(converted.cover_art.as_deref());
    MusicAlbumDto {
        id: converted.id,
        name: converted.name,
        artist: converted.artist,
        artist_id: converted.artist_id,
        cover_id: converted.cover_art,
        song_count: converted.song_count,
        duration_secs: converted.duration,
        year: converted.year,
        genre: converted.genre,
        created_ms: album.created.saturating_mul(1000),
        compilation: converted.is_compilation,
        starred: converted.starred.is_some(),
        rating: converted.user_rating.unwrap_or(0),
        play_count: u64::try_from(converted.play_count.unwrap_or(0)).unwrap_or(0),
        cover_url,
    }
}

/// Artist DTO from the shared Subsonic conversion over the view artist.
fn artist_dto(data: &UserStateData, artist: &MusicArtist, ctx: &CoverCtx) -> MusicArtistDto {
    let converted = artist_id3(artist, Some(&artist_annotations(data, artist)));
    let cover_url = ctx.url_for(converted.cover_art.as_deref());
    MusicArtistDto {
        id: converted.id,
        name: converted.name,
        cover_id: converted.cover_art,
        album_count: converted.album_count,
        starred: converted.starred.is_some(),
        rating: converted.user_rating.unwrap_or(0),
        cover_url,
    }
}

fn genre_dto(genre: &MusicGenre) -> MusicGenreDto {
    MusicGenreDto {
        name: genre.name.to_string(),
        song_count: u64::try_from(genre.song_count).unwrap_or(u64::MAX),
        album_count: u64::try_from(genre.album_count).unwrap_or(u64::MAX),
    }
}

/// Visible count, duration and cover id of one playlist, in one
/// pass over its entries by reference.
fn playlist_summary(view: &MusicView, entries: &[String]) -> (usize, u64, Option<String>) {
    let mut count: usize = 0;
    let mut duration: u64 = 0;
    let mut cover_id: Option<String> = None;
    for entry in entries {
        let Some(track) = view.track_by_id(entry.as_str()) else { continue };
        count += 1;
        duration += u64::from(track.duration_secs.unwrap_or(0));
        if cover_id.is_none() {
            cover_id = view.album_cover_id(track.album_id);
        }
    }
    (count, duration, cover_id)
}

/// Playlist DTO from header fields and one computed summary, for
/// list pages that read only the page playlists in full.
fn playlist_dto_from_header(
    view: &MusicView,
    header: &crate::api::model::PlaylistHeaderInfo,
    owner: &str,
    summary: &(usize, u64, Option<String>),
    ctx: &CoverCtx,
) -> MusicPlaylistDto {
    MusicPlaylistDto {
        id: header.id.clone(),
        name: header.name.clone(),
        comment: header.comment.clone(),
        owner: owner.to_string(),
        public: header.public,
        song_count: u64::try_from(summary.0).unwrap_or(u64::MAX),
        duration_secs: summary.1,
        created_ms: header.created_ms,
        changed_ms: header.changed_ms,
        cover_url: ctx.url_for(summary.2.as_deref()),
        source_url: header.source_url.clone(),
        revision: header.revision,
        view_revision: view.last_modified_ms(),
    }
}

fn track_dtos<'a>(
    view: &MusicView,
    data: &UserStateData,
    tracks: impl Iterator<Item = &'a MusicTrack>,
    ctx: &CoverCtx,
) -> Vec<MusicTrackDto> {
    tracks.map(|track| track_dto(view, data, track, ctx)).collect()
}

/// Quick picks: each counted play weighs `0.5^(age_days/14)`, so a
/// play loses half its weight every two weeks. Tracks that are no
/// longer visible never rank. Ties break by the latest play, then
/// by title and id, so the order is stable for a fixed `now_ms`.
/// Only the play history is indexed, never the whole catalog.
#[allow(clippy::cast_precision_loss)]
fn quick_pick_ids(view: &MusicView, data: &UserStateData, now_ms: i64) -> Vec<std::sync::Arc<str>> {
    let mut ranked: HashMap<std::sync::Arc<str>, (f64, i64, String)> = HashMap::new();
    for (track_id, played_at_ms) in &data.recent_plays {
        let Some(track) = view.track_by_id(track_id.as_str()) else { continue };
        let age_days = now_ms.saturating_sub(*played_at_ms).max(0) as f64 / DAY_MS as f64;
        let entry = ranked
            .entry(std::sync::Arc::clone(&track.id))
            .or_insert_with(|| (0.0, *played_at_ms, track.title.to_lowercase()));
        entry.0 += 0.5_f64.powf(age_days / 14.0);
        entry.1 = entry.1.max(*played_at_ms);
    }
    let mut ranked: Vec<(std::sync::Arc<str>, f64, i64, String)> =
        ranked.into_iter().map(|(id, (weight, latest, title))| (id, weight, latest, title)).collect();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.3.cmp(&b.3))
            .then_with(|| a.0.cmp(&b.0))
    });
    ranked.into_iter().take(QUICK_PICKS_CAP).map(|(id, _, _, _)| id).collect()
}

/// Listen again: the albums of the most recent plays, newest
/// first, each album once.
fn listen_again_album_indices(view: &MusicView, data: &UserStateData) -> Vec<usize> {
    let mut seen: HashSet<usize> = HashSet::new();
    let mut result: Vec<usize> = Vec::new();
    for (track_id, _) in data.recent_plays.iter().rev() {
        let Some(track) = view.track_by_id(track_id) else { continue };
        if view.album_by_index(track.album_id).is_none() || !seen.insert(track.album_id) {
            continue;
        }
        result.push(track.album_id);
        if result.len() >= LISTEN_AGAIN_CAP {
            break;
        }
    }
    result
}

/// Forgotten favourites: starred tracks and tracks played at
/// least three times that were not played in the last 60 days.
/// Most played first, then the oldest last play. Candidates come
/// from the star and play records, never from a catalog scan.
fn forgotten_favourite_ids(view: &MusicView, data: &UserStateData, now_ms: i64) -> Vec<std::sync::Arc<str>> {
    let cutoff = now_ms.saturating_sub(60 * DAY_MS);
    let mut candidates: HashMap<std::sync::Arc<str>, (u64, i64, String)> = HashMap::new();
    for track_id in data.starred.keys() {
        if let Some(track) = view.track_by_id(track_id.as_str()) {
            let stat = data.plays.get(track.id.as_ref());
            candidates.insert(
                std::sync::Arc::clone(&track.id),
                (
                    stat.map_or(0, |stat| stat.count),
                    stat.map_or(i64::MIN, |stat| stat.last_ms),
                    track.title.to_lowercase(),
                ),
            );
        }
    }
    for (track_id, stat) in &data.plays {
        if stat.count < 3 {
            continue;
        }
        if let Some(track) = view.track_by_id(track_id.as_str()) {
            candidates
                .entry(std::sync::Arc::clone(&track.id))
                .or_insert_with(|| (stat.count, stat.last_ms, track.title.to_lowercase()));
        }
    }
    let mut ranked: Vec<(std::sync::Arc<str>, u64, i64, String)> = candidates
        .into_iter()
        .filter(|(_, (_, last_ms, _))| *last_ms < cutoff)
        .map(|(id, (count, last_ms, title))| (id, count, last_ms, title))
        .collect();
    ranked.sort_by(|a, b| {
        b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)).then_with(|| a.3.cmp(&b.3)).then_with(|| a.0.cmp(&b.0))
    });
    ranked.into_iter().take(FORGOTTEN_CAP).map(|(id, _, _, _)| id).collect()
}

/// The home aggregation for one request at `now_ms`.
fn home_dto(view: &MusicView, data: &UserStateData, now_ms: i64, ctx: &CoverCtx) -> MusicHomeDto {
    let genres: Vec<MusicGenre> =
        view.genres_by_count().iter().map(|position| view.genres()[*position].clone()).take(HOME_GENRES_CAP).collect();
    MusicHomeDto {
        quick_picks: quick_pick_ids(view, data, now_ms)
            .iter()
            .filter_map(|id| view.track_by_id(id.as_ref()))
            .map(|track| track_dto(view, data, track, ctx))
            .collect(),
        listen_again: listen_again_album_indices(view, data)
            .iter()
            .filter_map(|position| view.album_by_index(*position))
            .map(|album| album_dto(view, data, album, ctx))
            .collect(),
        forgotten_favourites: forgotten_favourite_ids(view, data, now_ms)
            .iter()
            .filter_map(|id| view.track_by_id(id.as_ref()))
            .map(|track| track_dto(view, data, track, ctx))
            .collect(),
        recently_added: view
            .albums_by_recent()
            .iter()
            .copied()
            .take(RECENTLY_ADDED_CAP)
            .filter_map(|position| view.album_by_index(position))
            .map(|album| album_dto(view, data, album, ctx))
            .collect(),
        genres: genres.iter().map(genre_dto).collect(),
    }
}

async fn home_response(state: &Arc<AppState>, access: &MusicReadAccess, accept: Option<String>) -> Response {
    let view = &access.view;
    let ctx = &access.cover;
    match read_access_projection(state, access, |data| home_dto(view, data, now_ms(), ctx)).await {
        Ok(MusicHomeDto { quick_picks, listen_again, forgotten_favourites, recently_added, genres }) => {
            stream_json_or_bin_object_response(
                accept.as_deref(),
                Vec::new(),
                vec![
                    object_array_section("quick_picks", quick_picks.into_iter()),
                    object_array_section("listen_again", listen_again.into_iter()),
                    object_array_section("forgotten_favourites", forgotten_favourites.into_iter()),
                    object_array_section("recently_added", recently_added.into_iter()),
                    object_array_section("genres", genres.into_iter()),
                ],
                Vec::new(),
            )
        }
        Err(response) => response,
    }
}

async fn get_home(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    OriginalUri(uri): OriginalUri,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    match user_read_access(&state, &api_user, &uri).await {
        Ok(access) => home_response(&state, &access, accept).await,
        Err(response) => response,
    }
}

async fn admin_get_home(
    State(state): State<Arc<AppState>>,
    claims: Option<Extension<crate::api::auth_middleware::VerifiedClaims>>,
    Path(target_name): Path<String>,
    OriginalUri(uri): OriginalUri,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    match admin_read_access(&state, &target_name, &admin_issuer_name(claims.as_ref()), &uri).await {
        Ok(access) => home_response(&state, &access, accept).await,
        Err(response) => response,
    }
}

async fn albums_response(
    state: &Arc<AppState>,
    access: &MusicReadAccess,
    params: &Params,
    accept: Option<String>,
) -> Response {
    let (offset, limit) = match parse_paging(params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let sort = match parse_sort(params, &["name", "artist", "year", "recent", "frequent", "random"], "name") {
        Ok(sort) => sort,
        Err(response) => return response,
    };
    let seed = match parse_seed(params) {
        Ok(seed) => seed,
        Err(response) => return response,
    };
    let view = &access.view;
    let ctx = &access.cover;
    let albums_total = view.visible_album_indices().len();
    let (total, items) = match read_access_projection(state, access, |data| {
        let (total, page): (usize, Vec<usize>) = match sort {
            "recent" => user_album_list_page(view, view.index(), data, UserAlbumList::Recent, None, offset, limit),
            "frequent" => user_album_list_page(view, view.index(), data, UserAlbumList::Frequent, None, offset, limit),
            _ => {
                let list_type = match sort {
                    "artist" => AlbumListType::AlphabeticalByArtist,
                    "year" => AlbumListType::ByYear,
                    "random" => AlbumListType::Random,
                    _ => AlbumListType::AlphabeticalByName,
                };
                let indices = view.album_list(AlbumListQuery {
                    list_type,
                    offset,
                    size: limit,
                    music_folder_id: None,
                    from_year: None,
                    to_year: None,
                    genre: None,
                    seed,
                });
                (albums_total, indices)
            }
        };
        let items: Vec<MusicAlbumDto> = page
            .iter()
            .filter_map(|position| view.album_by_index(*position))
            .map(|album| album_dto(view, data, album, ctx))
            .collect();
        (total, items)
    })
    .await
    {
        Ok(projected) => projected,
        Err(response) => return response,
    };
    let mut header = vec![object_header_field("total", &total)];
    if sort == "random" {
        header.push(object_header_field("seed", &seed));
    }
    stream_json_or_bin_object_response(
        accept.as_deref(),
        header,
        vec![object_array_section("items", items.into_iter())],
        Vec::new(),
    )
}

async fn get_albums(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<Params>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    match user_read_access(&state, &api_user, &uri).await {
        Ok(access) => albums_response(&state, &access, &params, accept).await,
        Err(response) => response,
    }
}

async fn admin_get_albums(
    State(state): State<Arc<AppState>>,
    claims: Option<Extension<crate::api::auth_middleware::VerifiedClaims>>,
    Path(target_name): Path<String>,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<Params>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    match admin_read_access(&state, &target_name, &admin_issuer_name(claims.as_ref()), &uri).await {
        Ok(access) => albums_response(&state, &access, &params, accept).await,
        Err(response) => response,
    }
}

async fn album_response(
    state: &Arc<AppState>,
    access: &MusicReadAccess,
    id: &str,
    params: &Params,
    accept: Option<String>,
) -> Response {
    let (offset, limit) = match parse_paging(params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let ctx = &access.cover;
    let view = &access.view;
    let detail = match read_access_projection(state, access, |data| {
        view.album_by_id(id).map(|album| MusicAlbumDetailDto {
            album: album_dto(view, data, album, ctx),
            tracks: track_dtos(
                view,
                data,
                album
                    .track_ids
                    .iter()
                    .skip(offset)
                    .take(limit)
                    .filter_map(|position| view.index().tracks().get(*position)),
                ctx,
            ),
            tracks_total: album.track_ids.len(),
        })
    })
    .await
    {
        Ok(detail) => detail,
        Err(response) => return response,
    };
    let Some(MusicAlbumDetailDto { album, tracks, tracks_total }) = detail else { return not_found() };
    stream_json_or_bin_object_response(
        accept.as_deref(),
        vec![
            object_header_field("album", &album),
            object_header_field("tracks_total", &tracks_total),
            object_header_field("offset", &offset),
            object_header_field("limit", &limit),
        ],
        vec![object_array_section("tracks", tracks.into_iter())],
        Vec::new(),
    )
}

async fn get_album(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    OriginalUri(uri): OriginalUri,
    Path(id): Path<String>,
    Query(params): Query<Params>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    match user_read_access(&state, &api_user, &uri).await {
        Ok(access) => album_response(&state, &access, &id, &params, accept).await,
        Err(response) => response,
    }
}

async fn admin_get_album(
    State(state): State<Arc<AppState>>,
    claims: Option<Extension<crate::api::auth_middleware::VerifiedClaims>>,
    Path((target_name, id)): Path<(String, String)>,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<Params>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    match admin_read_access(&state, &target_name, &admin_issuer_name(claims.as_ref()), &uri).await {
        Ok(access) => album_response(&state, &access, &id, &params, accept).await,
        Err(response) => response,
    }
}

async fn artists_response(
    state: &Arc<AppState>,
    access: &MusicReadAccess,
    params: &Params,
    accept: Option<String>,
) -> Response {
    let (offset, limit) = match parse_paging(params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let view = &access.view;
    let ordered: Vec<usize> = view
        .top_level_artists(None)
        .iter()
        .flat_map(|group| group.artist_ids.iter().copied())
        .filter(|position| view.artist_by_index(*position).is_some())
        .collect();
    let page = page_of(&ordered, offset, limit);
    let ctx = &access.cover;
    let (total, items) = match read_access_projection(state, access, |data| {
        let items: Vec<MusicArtistDto> = page
            .items
            .iter()
            .filter_map(|position| view.artist_by_index(*position))
            .map(|artist| artist_dto(data, artist, ctx))
            .collect();
        (page.total, items)
    })
    .await
    {
        Ok(projected) => projected,
        Err(response) => return response,
    };
    stream_json_or_bin_object_response(
        accept.as_deref(),
        vec![object_header_field("total", &total)],
        vec![object_array_section("items", items.into_iter())],
        Vec::new(),
    )
}

/// Top tracks of one artist from the user's plays: credited
/// tracks with a play count, most played first, plus the credited
/// total before paging and a revision token over the whole
/// ranked list. Candidates come from the play records, so a
/// guest credit on another artist's album counts too and the
/// cost follows the history, not the catalog. Only the first
/// `limit` ranks sort: a partial selection keeps the rest
/// unsorted past the page, while the token still covers every
/// credited entry.
fn top_track_ids(
    view: &MusicView,
    data: &UserStateData,
    artist_id: &str,
    limit: usize,
) -> (Vec<std::sync::Arc<str>>, usize, u64) {
    let Some(artist_position) = view.artist_position(artist_id) else {
        return (Vec::new(), 0, top_tracks_revision(&[]));
    };
    if view.artist_by_id(artist_id).is_none() {
        return (Vec::new(), 0, top_tracks_revision(&[]));
    }
    let mut scored: Vec<(std::sync::Arc<str>, u64, i64, String)> = Vec::new();
    for (track_id, stat) in &data.plays {
        if stat.count == 0 {
            continue;
        }
        let Some(track) = view.track_by_id(track_id.as_str()) else { continue };
        if !track.artist_ids.contains(&artist_position) && !track.album_artist_ids.contains(&artist_position) {
            continue;
        }
        scored.push((std::sync::Arc::clone(&track.id), stat.count, stat.last_ms, track.title.to_lowercase()));
    }
    let total = scored.len();
    let revision = top_tracks_revision(&scored);
    let by_rank = |a: &(std::sync::Arc<str>, u64, i64, String), b: &(std::sync::Arc<str>, u64, i64, String)| {
        b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)).then_with(|| a.3.cmp(&b.3)).then_with(|| a.0.cmp(&b.0))
    };
    if scored.len() > limit {
        if limit == 0 {
            return (Vec::new(), total, revision);
        }
        scored.select_nth_unstable_by(limit - 1, by_rank);
        scored.truncate(limit);
    }
    scored.sort_by(by_rank);
    (scored.into_iter().map(|(id, _, _, _)| id).collect(), total, revision)
}

/// The ranking token of one scored top-track list: a commutative
/// FNV-1a fold over every credited entry (track id, play count,
/// last play time and title). It changes when a play moves the
/// ranking, when catalog visibility or credits change the
/// credited set, or when a title changes a tie-break, and it
/// stays equal for equal lists regardless of page or map order.
/// Zero stays reserved for an unknown token.
fn top_tracks_revision(scored: &[(std::sync::Arc<str>, u64, i64, String)]) -> u64 {
    fn mix(mut hash: u64, bytes: &[u8]) -> u64 {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }
    let mut token = mix(0xcbf2_9ce4_8422_2325, &(scored.len() as u64).to_le_bytes());
    for (id, count, last_ms, title) in scored {
        let mut entry = 0xcbf2_9ce4_8422_2325_u64;
        entry = mix(entry, id.as_bytes());
        entry = mix(entry, &[0]);
        entry = mix(entry, title.as_bytes());
        entry = mix(entry, &count.to_le_bytes());
        entry = mix(entry, &last_ms.to_le_bytes());
        token = token.wrapping_add(entry.rotate_left(29));
    }
    if token == 0 {
        1
    } else {
        token
    }
}

async fn get_artists(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<Params>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    match user_read_access(&state, &api_user, &uri).await {
        Ok(access) => artists_response(&state, &access, &params, accept).await,
        Err(response) => response,
    }
}

async fn admin_get_artists(
    State(state): State<Arc<AppState>>,
    claims: Option<Extension<crate::api::auth_middleware::VerifiedClaims>>,
    Path(target_name): Path<String>,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<Params>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    match admin_read_access(&state, &target_name, &admin_issuer_name(claims.as_ref()), &uri).await {
        Ok(access) => artists_response(&state, &access, &params, accept).await,
        Err(response) => response,
    }
}

async fn artist_response(
    state: &Arc<AppState>,
    access: &MusicReadAccess,
    id: &str,
    params: &Params,
    accept: Option<String>,
) -> Response {
    let (offset, limit) = match parse_paging(params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let (albums_offset, albums_limit) = match parse_albums_paging(params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let view = &access.view;
    let ctx = &access.cover;
    let detail = match read_access_projection(state, access, |data| {
        view.artist_by_id(id).map(|artist| {
            let (ranked, top_tracks_total, top_tracks_revision) =
                top_track_ids(view, data, id, offset.saturating_add(limit));
            MusicArtistDetailDto {
                artist: artist_dto(data, artist, ctx),
                albums: artist
                    .album_ids
                    .iter()
                    .skip(albums_offset)
                    .take(albums_limit)
                    .filter_map(|position| view.album_by_index(*position))
                    .map(|album| album_dto(view, data, album, ctx))
                    .collect(),
                top_tracks: ranked
                    .into_iter()
                    .skip(offset)
                    .take(limit)
                    .filter_map(|track_id| view.track_by_id(track_id.as_ref()))
                    .map(|track| track_dto(view, data, track, ctx))
                    .collect(),
                albums_total: artist.album_ids.len(),
                top_tracks_total,
                top_tracks_revision,
            }
        })
    })
    .await
    {
        Ok(detail) => detail,
        Err(response) => return response,
    };
    let Some(MusicArtistDetailDto {
        artist: artist_value,
        albums,
        top_tracks,
        albums_total,
        top_tracks_total,
        top_tracks_revision,
    }) = detail
    else {
        return not_found();
    };
    stream_json_or_bin_object_response(
        accept.as_deref(),
        vec![
            object_header_field("artist", &artist_value),
            object_header_field("albums_total", &albums_total),
            object_header_field("top_tracks_total", &top_tracks_total),
            object_header_field("top_tracks_revision", &top_tracks_revision),
            object_header_field("albums_offset", &albums_offset),
            object_header_field("albums_limit", &albums_limit),
        ],
        vec![
            object_array_section("albums", albums.into_iter()),
            object_array_section("top_tracks", top_tracks.into_iter()),
        ],
        Vec::new(),
    )
}

async fn get_artist(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    OriginalUri(uri): OriginalUri,
    Path(id): Path<String>,
    Query(params): Query<Params>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    match user_read_access(&state, &api_user, &uri).await {
        Ok(access) => artist_response(&state, &access, &id, &params, accept).await,
        Err(response) => response,
    }
}

async fn admin_get_artist(
    State(state): State<Arc<AppState>>,
    claims: Option<Extension<crate::api::auth_middleware::VerifiedClaims>>,
    Path((target_name, id)): Path<(String, String)>,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<Params>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    match admin_read_access(&state, &target_name, &admin_issuer_name(claims.as_ref()), &uri).await {
        Ok(access) => artist_response(&state, &access, &id, &params, accept).await,
        Err(response) => response,
    }
}

async fn songs_response(
    state: &Arc<AppState>,
    access: &MusicReadAccess,
    params: &Params,
    accept: Option<String>,
) -> Response {
    let (offset, limit) = match parse_paging(params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let sort = match parse_sort(params, &["title", "artist", "recent"], "title") {
        Ok(sort) => sort,
        Err(response) => return response,
    };
    let view = &access.view;
    let ctx = &access.cover;
    let (total, items) = match read_access_projection(state, access, |data| {
        let index = view.index();
        // Title and artist orders come from the view cache. The
        // recent order sorts only the played tracks; every other
        // track ties at zero and keeps title order behind them.
        let page_ids: Vec<std::sync::Arc<str>> = match sort {
            "artist" => view
                .tracks_by_artist()
                .iter()
                .skip(offset)
                .take(limit)
                .filter_map(|position| index.tracks().get(*position))
                .map(|track| std::sync::Arc::clone(&track.id))
                .collect(),
            "recent" => {
                let mut played: Vec<(std::sync::Arc<str>, i64, String)> = Vec::new();
                for (track_id, stat) in &data.plays {
                    if stat.last_ms <= 0 {
                        continue;
                    }
                    if let Some(track) = view.track_by_id(track_id.as_str()) {
                        played.push((std::sync::Arc::clone(&track.id), stat.last_ms, track.title.to_lowercase()));
                    }
                }
                played.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)).then_with(|| a.0.cmp(&b.0)));
                let played_len = played.len();
                let mut ids: Vec<std::sync::Arc<str>> = Vec::with_capacity(limit);
                if offset < played_len {
                    ids.extend(played.iter().skip(offset).take(limit).map(|(id, _, _)| std::sync::Arc::clone(id)));
                }
                if ids.len() < limit {
                    let mut skip = offset.saturating_sub(played_len);
                    for position in view.tracks_by_title() {
                        if ids.len() >= limit {
                            break;
                        }
                        let track = &index.tracks()[*position];
                        if data.plays.get(track.id.as_ref()).is_some_and(|stat| stat.last_ms > 0) {
                            continue;
                        }
                        if skip > 0 {
                            skip -= 1;
                            continue;
                        }
                        ids.push(std::sync::Arc::clone(&track.id));
                    }
                }
                ids
            }
            _ => view
                .tracks_by_title()
                .iter()
                .skip(offset)
                .take(limit)
                .filter_map(|position| index.tracks().get(*position))
                .map(|track| std::sync::Arc::clone(&track.id))
                .collect(),
        };
        let items: Vec<MusicTrackDto> = page_ids
            .iter()
            .filter_map(|id| view.track_by_id(id.as_ref()))
            .map(|track| track_dto(view, data, track, ctx))
            .collect();
        (view.visible_track_count(), items)
    })
    .await
    {
        Ok(projected) => projected,
        Err(response) => return response,
    };
    stream_json_or_bin_object_response(
        accept.as_deref(),
        vec![object_header_field("total", &total)],
        vec![object_array_section("items", items.into_iter())],
        Vec::new(),
    )
}

async fn get_songs(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<Params>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    match user_read_access(&state, &api_user, &uri).await {
        Ok(access) => songs_response(&state, &access, &params, accept).await,
        Err(response) => response,
    }
}

async fn admin_get_songs(
    State(state): State<Arc<AppState>>,
    claims: Option<Extension<crate::api::auth_middleware::VerifiedClaims>>,
    Path(target_name): Path<String>,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<Params>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    match admin_read_access(&state, &target_name, &admin_issuer_name(claims.as_ref()), &uri).await {
        Ok(access) => songs_response(&state, &access, &params, accept).await,
        Err(response) => response,
    }
}

fn genres_response(access: &MusicReadAccess, params: &Params, accept: Option<&str>) -> Response {
    let (offset, limit) = match parse_paging(params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let view = &access.view;
    let ordered = view.genres_by_name();
    let total = ordered.len();
    let items: Vec<MusicGenreDto> =
        ordered.iter().skip(offset).take(limit).map(|position| genre_dto(&view.genres()[*position])).collect();
    stream_json_or_bin_object_response(
        accept,
        vec![object_header_field("total", &total)],
        vec![object_array_section("items", items.into_iter())],
        Vec::new(),
    )
}

async fn get_genres(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<Params>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    match user_read_access(&state, &api_user, &uri).await {
        Ok(access) => genres_response(&access, &params, accept.as_deref()),
        Err(response) => response,
    }
}

async fn admin_get_genres(
    State(state): State<Arc<AppState>>,
    claims: Option<Extension<crate::api::auth_middleware::VerifiedClaims>>,
    Path(target_name): Path<String>,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<Params>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    match admin_read_access(&state, &target_name, &admin_issuer_name(claims.as_ref()), &uri).await {
        Ok(access) => genres_response(&access, &params, accept.as_deref()),
        Err(response) => response,
    }
}

async fn genre_response(
    state: &Arc<AppState>,
    access: &MusicReadAccess,
    name: &str,
    params: &Params,
    accept: Option<String>,
) -> Response {
    let (offset, limit) = match parse_paging(params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let view = &access.view;
    let wanted = name.trim().to_lowercase();
    let Some(genre) = view.genres().iter().find(|genre| genre.name.to_lowercase() == wanted).cloned() else {
        return not_found();
    };
    let album_indices = view.album_list(AlbumListQuery {
        list_type: AlbumListType::ByGenre,
        offset,
        size: limit,
        music_folder_id: None,
        from_year: None,
        to_year: None,
        genre: Some(genre.name.as_ref()),
        seed: 0,
    });
    let song_indices = view.songs_by_genre(genre.name.as_ref(), limit, offset, None);
    let ctx = &access.cover;
    let detail = match read_access_projection(state, access, |data| MusicGenreDetailDto {
        genre: genre_dto(&genre),
        albums: album_indices
            .iter()
            .filter_map(|position| view.album_by_index(*position))
            .map(|album| album_dto(view, data, album, ctx))
            .collect(),
        songs: track_dtos(
            view,
            data,
            song_indices.iter().filter_map(|position| view.index().tracks().get(*position)),
            ctx,
        ),
        albums_total: genre.album_count,
        songs_total: genre.song_count,
    })
    .await
    {
        Ok(detail) => detail,
        Err(response) => return response,
    };
    let MusicGenreDetailDto { genre: genre_value, albums, songs, albums_total, songs_total } = detail;
    stream_json_or_bin_object_response(
        accept.as_deref(),
        vec![object_header_field("genre", &genre_value)],
        vec![object_array_section("albums", albums.into_iter()), object_array_section("songs", songs.into_iter())],
        vec![object_header_field("albums_total", &albums_total), object_header_field("songs_total", &songs_total)],
    )
}

async fn get_genre(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    OriginalUri(uri): OriginalUri,
    Path(name): Path<String>,
    Query(params): Query<Params>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    match user_read_access(&state, &api_user, &uri).await {
        Ok(access) => genre_response(&state, &access, &name, &params, accept).await,
        Err(response) => response,
    }
}

async fn admin_get_genre(
    State(state): State<Arc<AppState>>,
    claims: Option<Extension<crate::api::auth_middleware::VerifiedClaims>>,
    Path((target_name, name)): Path<(String, String)>,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<Params>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    match admin_read_access(&state, &target_name, &admin_issuer_name(claims.as_ref()), &uri).await {
        Ok(access) => genre_response(&state, &access, &name, &params, accept).await,
        Err(response) => response,
    }
}

/// The playlist page of the admin API. The admin read access owns
/// no playlists, so the page is empty unless the target view ever
/// gains shared ones.
async fn admin_get_playlists(
    State(state): State<Arc<AppState>>,
    claims: Option<Extension<crate::api::auth_middleware::VerifiedClaims>>,
    Path(target_name): Path<String>,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<Params>,
) -> Response {
    let access = match admin_read_access(&state, &target_name, &admin_issuer_name(claims.as_ref()), &uri).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let (offset, limit) = match parse_paging(&params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let playlists: Vec<MusicPlaylistDto> = access
        .empty
        .playlists
        .iter()
        .map(|playlist| {
            let header = crate::api::model::PlaylistHeaderInfo::from_playlist(playlist);
            playlist_dto_from_header(&access.view, &header, "", &(playlist.entries.len(), 0, None), &access.cover)
        })
        .collect();
    Json(page_of(&playlists, offset, limit)).into_response()
}

async fn admin_get_playlist(
    State(state): State<Arc<AppState>>,
    claims: Option<Extension<crate::api::auth_middleware::VerifiedClaims>>,
    Path((target_name, _id)): Path<(String, String)>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    match admin_read_access(&state, &target_name, &admin_issuer_name(claims.as_ref()), &uri).await {
        Ok(_) => not_found(),
        Err(response) => response,
    }
}

/// Visible count, duration and cover of one listed playlist,
/// computed at page time from the rechecked playlist entries.
type PlaylistSummary = (usize, u64, Option<String>);

/// One listed playlist: its owner and its header, read without
/// walking its entries.
type PlaylistListingEntry = (String, crate::api::model::PlaylistHeaderInfo);

/// Lightweight headers first, summaries only for the page: own
/// headers come from the epoch read, other owners contribute
/// public headers read under their own locks, and unloaded
/// owners from the shared disk listing. The page build
/// rechecks each item and computes its summary from that same
/// read, so off-page entries are never walked. With `own_only`
/// only the caller's playlists list.
#[allow(clippy::result_large_err)]
async fn playlist_listing(
    state: &Arc<AppState>,
    access: &MusicAccess,
    username: &str,
    own_only: bool,
) -> Result<Vec<PlaylistListingEntry>, Response> {
    let own_headers = read_projection(state, access, |data| {
        data.playlists.iter().map(crate::api::model::PlaylistHeaderInfo::from_playlist).collect::<Vec<_>>()
    })
    .await?;
    let mut headers: Vec<PlaylistListingEntry> =
        own_headers.into_iter().map(|header| (username.to_string(), header)).collect();
    if own_only {
        return Ok(headers);
    }
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert(username.to_string());
    for owner in state.subsonic_users.usernames() {
        if owner == username {
            continue;
        }
        let Some(key) = state.subsonic_users.key_for_username(&owner) else { continue };
        if !state.subsonic_users.is_loaded(&key) {
            continue;
        }
        if let Ok(owned) = state
            .subsonic_users
            .read(&key, |data| {
                data.playlists
                    .iter()
                    .filter(|playlist| playlist.public)
                    .map(crate::api::model::PlaylistHeaderInfo::from_playlist)
                    .collect::<Vec<_>>()
            })
            .await
        {
            seen.insert(owner.clone());
            headers.extend(owned.into_iter().map(|header| (owner.clone(), header)));
        }
    }
    for listing in state.subsonic_users.disk_snapshots_cached().await {
        if seen.contains(&listing.username) {
            continue;
        }
        let Some(key) = state.subsonic_users.key_for_username(&listing.username) else { continue };
        if state.subsonic_users.is_loaded(&key) {
            continue;
        }
        for header in listing.playlists.into_iter().filter(|header| header.public) {
            headers.push((listing.username.clone(), header));
        }
    }
    // The listing await can outlive the account: when the
    // incarnation changed meanwhile, the copied own playlists
    // belong to a deleted account and the call answers not found
    // instead of serving them.
    match state.subsonic_users.read_if_epoch(&access.key, access.epoch, |_| ()).await {
        Ok(Some(())) => Ok(headers),
        Ok(None) | Err(UserStateError::Stale | UserStateError::Retired) => Err(music_not_available()),
        Err(err) => {
            log::warn!("music user state load failed: {err}");
            Err(error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"))
        }
    }
}

/// The page-time recheck of one listed playlist against the
/// owner's current record: the playlist must still exist (and
/// stay public for another owner), then its header and summary
/// come from this same read, so off-page entries are never
/// walked for a summary.
fn playlist_page_entry(
    view: &MusicView,
    data: &UserStateData,
    header: &crate::api::model::PlaylistHeaderInfo,
    own: bool,
) -> Option<(crate::api::model::PlaylistHeaderInfo, PlaylistSummary)> {
    let playlist = data.playlists.iter().find(|playlist| playlist.id == header.id)?;
    if !own && !playlist.public {
        return None;
    }
    Some((crate::api::model::PlaylistHeaderInfo::from_playlist(playlist), playlist_summary(view, &playlist.entries)))
}

/// One page DTO from its listed header. A loaded owner is
/// rechecked under its lock at page time: a playlist that
/// meanwhile turned private or was deleted drops out, and its
/// summary is computed from that same read. An owner unloaded
/// at page time reads that one playlist's entries from disk for
/// its summary.
#[allow(clippy::result_large_err)]
async fn playlist_page_dto(
    state: &Arc<AppState>,
    access: &MusicAccess,
    username: &str,
    ctx: &CoverCtx,
    owner: &str,
    header: &crate::api::model::PlaylistHeaderInfo,
) -> Result<Option<MusicPlaylistDto>, Response> {
    let view = &access.view;
    let fresh = if owner == username {
        read_projection(state, access, |data| playlist_page_entry(view, data, header, true)).await?
    } else {
        let Some(key) = state.subsonic_users.key_for_username(owner) else { return Ok(None) };
        if state.subsonic_users.is_loaded(&key) {
            let view_ref = &access.view;
            state
                .subsonic_users
                .read(&key, |data| playlist_page_entry(view_ref, data, header, false))
                .await
                .ok()
                .flatten()
        } else {
            state.subsonic_users.public_playlist_of(owner, &header.id).await.map(|playlist| {
                let summary = playlist_summary(view, &playlist.entries);
                (crate::api::model::PlaylistHeaderInfo::from_playlist(&playlist), summary)
            })
        }
    };
    Ok(fresh.map(|(header, summary)| playlist_dto_from_header(view, &header, owner, &summary, ctx)))
}

/// Ids of the wanted playlists that still exist in one owner
/// record (and stay public for another owner). One pass over
/// the record; the wanted set bounds the answer to this
/// request's listing.
fn eligible_playlist_ids(data: &UserStateData, wanted: &HashSet<String>, own: bool) -> HashSet<String> {
    data.playlists
        .iter()
        .filter(|playlist| (own || playlist.public) && wanted.contains(&playlist.id))
        .map(|playlist| playlist.id.clone())
        .collect()
}

/// Total and page sliced from the eligible headers only, so the
/// count and the page indices describe the same list: a header
/// dropping out at recheck time shrinks both instead of
/// answering a short page under the old total.
fn playlist_page_from_eligible(
    headers: Vec<PlaylistListingEntry>,
    eligible: &[bool],
    offset: usize,
    limit: usize,
) -> (usize, Vec<PlaylistListingEntry>) {
    let eligible_headers: Vec<PlaylistListingEntry> =
        headers.into_iter().zip(eligible.iter()).filter(|(_, keep)| **keep).map(|(header, _)| header).collect();
    let total = eligible_headers.len();
    let page = eligible_headers.into_iter().skip(offset).take(limit).collect();
    (total, page)
}

/// Page-time eligibility of every listed header, aligned with
/// the listing order. Each owner is rechecked in one read (the
/// caller's own record through the epoch-fenced projection, a
/// loaded owner under its lock, an unloaded owner against its
/// listing headers), so a playlist deleted or turned private
/// since the listing drops out before total and slice.
#[allow(clippy::result_large_err)]
async fn playlist_eligibility_flags(
    state: &Arc<AppState>,
    access: &MusicAccess,
    username: &str,
    headers: &[PlaylistListingEntry],
) -> Result<Vec<bool>, Response> {
    use std::collections::hash_map::Entry;
    let mut flags = vec![false; headers.len()];
    let mut owners: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, (owner, _)) in headers.iter().enumerate() {
        match groups.entry(owner.clone()) {
            Entry::Vacant(entry) => {
                owners.push(owner.clone());
                entry.insert(vec![index]);
            }
            Entry::Occupied(mut entry) => entry.get_mut().push(index),
        }
    }
    for owner in owners {
        let Some(indices) = groups.remove(&owner) else { continue };
        let wanted: HashSet<String> = indices.iter().map(|&index| headers[index].1.id.clone()).collect();
        let eligible_ids: HashSet<String> = if owner == username {
            read_projection(state, access, |data| eligible_playlist_ids(data, &wanted, true)).await?
        } else if let Some(key) = state.subsonic_users.key_for_username(&owner) {
            if state.subsonic_users.is_loaded(&key) {
                state
                    .subsonic_users
                    .read(&key, |data| eligible_playlist_ids(data, &wanted, false))
                    .await
                    .unwrap_or_default()
            } else {
                // An unloaded owner answers from the listing
                // headers themselves: eligible while public.
                indices
                    .iter()
                    .filter(|&&index| headers[index].1.public)
                    .map(|&index| headers[index].1.id.clone())
                    .collect()
            }
        } else {
            HashSet::new()
        };
        for index in indices {
            flags[index] = eligible_ids.contains(&headers[index].1.id);
        }
    }
    Ok(flags)
}

async fn get_playlists(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<Params>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let (offset, limit) = match parse_paging(&params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let own_only = match params.get("own").map(String::as_str) {
        Some("true") => true,
        Some("false") | None => false,
        Some(_) => return bad_request("invalid_own"),
    };
    let ctx = CoverCtx::new(&state, &access, &uri);
    let username = api_user.user.username.clone();
    let headers = match playlist_listing(&state, &access, &username, own_only).await {
        Ok(headers) => headers,
        Err(response) => return response,
    };
    let flags = match playlist_eligibility_flags(&state, &access, &username, &headers).await {
        Ok(flags) => flags,
        Err(response) => return response,
    };
    let (total, page) = playlist_page_from_eligible(headers, &flags, offset, limit);
    let mut items: Vec<MusicPlaylistDto> = Vec::new();
    for (owner, header) in page {
        let dto = match playlist_page_dto(&state, &access, &username, &ctx, &owner, &header).await {
            Ok(dto) => dto,
            Err(response) => return response,
        };
        if let Some(dto) = dto {
            items.push(dto);
        }
    }
    stream_json_or_bin_object_response(
        accept.as_deref(),
        vec![object_header_field("total", &total)],
        vec![object_array_section("items", items.into_iter())],
        Vec::new(),
    )
}

/// Parses the playlist detail paging: `offset` (default 0) and
/// `limit` (default 50, maximum 500).
#[allow(clippy::result_large_err)]
fn parse_playlist_paging(params: &Params) -> Result<(usize, usize), Response> {
    let offset = match params.get("offset") {
        Some(raw) => raw.parse::<usize>().map_err(|_| bad_request("invalid_offset"))?,
        None => 0,
    };
    let limit = match params.get("limit") {
        Some(raw) => {
            let parsed: usize = raw.parse().map_err(|_| bad_request("invalid_limit"))?;
            if parsed == 0 {
                return Err(bad_request("invalid_limit"));
            }
            parsed.min(MAX_LIMIT)
        }
        None => DEFAULT_LIMIT,
    };
    Ok((offset, limit))
}

/// The flattened playlist fields of a playlist detail answer, in
/// DTO order. The detail DTO flattens its playlist to the top
/// level, so the streamed header carries the same fields.
fn playlist_header_fields(playlist: &MusicPlaylistDto) -> Vec<ObjectHeaderField> {
    vec![
        object_header_field("id", &playlist.id),
        object_header_field("name", &playlist.name),
        object_header_field("comment", &playlist.comment),
        object_header_field("owner", &playlist.owner),
        object_header_field("public", &playlist.public),
        object_header_field("song_count", &playlist.song_count),
        object_header_field("duration_secs", &playlist.duration_secs),
        object_header_field("created_ms", &playlist.created_ms),
        object_header_field("changed_ms", &playlist.changed_ms),
        object_header_field("cover_url", &playlist.cover_url),
        object_header_field("source_url", &playlist.source_url),
        object_header_field("revision", &playlist.revision),
        object_header_field("view_revision", &playlist.view_revision),
    ]
}

/// Streams one playlist detail answer in the list envelope shape:
/// the flattened playlist fields and the visible `total` first,
/// then one page of `items` one at a time.
fn stream_playlist_detail(
    accept: Option<&str>,
    playlist: &MusicPlaylistDto,
    total: usize,
    tracks: Vec<MusicTrackDto>,
) -> Response {
    let mut header = playlist_header_fields(playlist);
    header.push(object_header_field("total", &total));
    stream_json_or_bin_object_response(
        accept,
        header,
        vec![object_array_section("items", tracks.into_iter())],
        Vec::new(),
    )
}

async fn get_playlist(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    OriginalUri(uri): OriginalUri,
    Path(id): Path<String>,
    Query(params): Query<Params>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let (offset, limit) = match parse_playlist_paging(&params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let ctx = CoverCtx::new(&state, &access, &uri);
    let view = &access.view;
    let username = api_user.user.username.clone();
    let own = match read_projection(&state, &access, |data| {
        data.playlists.iter().find(|playlist| playlist.id == id).map(|playlist| {
            // One pass: visible total, duration, cover and the page
            // tracks come from the same entry walk.
            let mut total: usize = 0;
            let mut duration: u64 = 0;
            let mut cover_id: Option<String> = None;
            let mut page: Vec<&MusicTrack> = Vec::new();
            for entry in &playlist.entries {
                let Some(track) = view.track_by_id(entry.as_str()) else { continue };
                if cover_id.is_none() {
                    cover_id = view.album_cover_id(track.album_id);
                }
                duration += u64::from(track.duration_secs.unwrap_or(0));
                if total >= offset && page.len() < limit {
                    page.push(track);
                }
                total += 1;
            }
            let header = crate::api::model::PlaylistHeaderInfo::from_playlist(playlist);
            let dto = playlist_dto_from_header(view, &header, &username, &(total, duration, cover_id), &ctx);
            let tracks = track_dtos(view, data, page.into_iter(), &ctx);
            (dto, total, tracks)
        })
    })
    .await
    {
        Ok(own) => own,
        Err(response) => return response,
    };
    if let Some((dto, total, tracks)) = own {
        return stream_playlist_detail(accept.as_deref(), &dto, total, tracks);
    }
    if let Some((owner, playlist)) = playlist_owner(&state, &id).await {
        if playlist.public {
            // One pass over the loaded snapshot, no entry clone:
            // summary and page track ids come from the same walk.
            let mut total: usize = 0;
            let mut duration: u64 = 0;
            let mut cover_id: Option<String> = None;
            let mut page_ids: Vec<String> = Vec::new();
            for entry in &playlist.entries {
                let Some(track) = view.track_by_id(entry.as_str()) else { continue };
                if cover_id.is_none() {
                    cover_id = view.album_cover_id(track.album_id);
                }
                duration += u64::from(track.duration_secs.unwrap_or(0));
                if total >= offset && page_ids.len() < limit {
                    page_ids.push(track.id.to_string());
                }
                total += 1;
            }
            let header = crate::api::model::PlaylistHeaderInfo::from_playlist(&playlist);
            let dto = playlist_dto_from_header(view, &header, &owner, &(total, duration, cover_id), &ctx);
            let tracks = match read_projection(&state, &access, |data| {
                track_dtos(view, data, page_ids.iter().filter_map(|track_id| view.track_by_id(track_id.as_str())), &ctx)
            })
            .await
            {
                Ok(tracks) => tracks,
                Err(response) => return response,
            };
            return stream_playlist_detail(accept.as_deref(), &dto, total, tracks);
        }
    }
    not_found()
}

async fn search_response(
    state: &Arc<AppState>,
    access: &MusicReadAccess,
    params: &Params,
    accept: Option<String>,
) -> Response {
    let (offset, limit) = match parse_paging(params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let query = match params.get("q") {
        Some(query) if !query.trim().is_empty() => query.clone(),
        _ => return bad_request("missing_query"),
    };
    let view = &access.view;
    let results = view.search3(&SearchQuery {
        query: &query,
        artist_offset: offset,
        artist_count: limit,
        album_offset: offset,
        album_count: limit,
        song_offset: offset,
        song_count: limit,
        music_folder_id: None,
    });
    let ctx = &access.cover;
    let detail = match read_access_projection(state, access, |data| MusicSearchDto {
        songs: track_dtos(
            view,
            data,
            results.songs.items.iter().filter_map(|position| view.index().tracks().get(*position)),
            ctx,
        ),
        albums: results
            .albums
            .items
            .iter()
            .filter_map(|position| view.album_by_index(*position))
            .map(|album| album_dto(view, data, album, ctx))
            .collect(),
        artists: results
            .artists
            .items
            .iter()
            .filter_map(|position| view.artist_by_index(*position))
            .map(|artist| artist_dto(data, artist, ctx))
            .collect(),
        songs_total: results.songs.total,
        albums_total: results.albums.total,
        artists_total: results.artists.total,
    })
    .await
    {
        Ok(detail) => detail,
        Err(response) => return response,
    };
    let MusicSearchDto { songs, albums, artists, songs_total, albums_total, artists_total } = detail;
    stream_json_or_bin_object_response(
        accept.as_deref(),
        vec![
            object_header_field("songs_total", &songs_total),
            object_header_field("albums_total", &albums_total),
            object_header_field("artists_total", &artists_total),
        ],
        vec![
            object_array_section("songs", songs.into_iter()),
            object_array_section("albums", albums.into_iter()),
            object_array_section("artists", artists.into_iter()),
        ],
        Vec::new(),
    )
}

async fn get_search(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<Params>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    match user_read_access(&state, &api_user, &uri).await {
        Ok(access) => search_response(&state, &access, &params, accept).await,
        Err(response) => response,
    }
}

async fn admin_get_search(
    State(state): State<Arc<AppState>>,
    claims: Option<Extension<crate::api::auth_middleware::VerifiedClaims>>,
    Path(target_name): Path<String>,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<Params>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    match admin_read_access(&state, &target_name, &admin_issuer_name(claims.as_ref()), &uri).await {
        Ok(access) => search_response(&state, &access, &params, accept).await,
        Err(response) => response,
    }
}

async fn lyrics_response(state: &Arc<AppState>, access: &MusicReadAccess, track_id: &str) -> Response {
    let view = &access.view;
    let Some(track) = view.track_by_id(track_id).cloned() else { return not_found() };
    let tags = view.index().track_tags(&track);
    let dto = if let Some(parsed) = sidecar_lrc(state, &tags).await {
        MusicLyricsDto {
            track_id: track_id.to_string(),
            synced: true,
            offset_ms: parsed.offset_ms,
            lines: parsed
                .lines
                .iter()
                .map(|line| MusicLyricsLineDto { start_ms: Some(line.start_ms), value: line.value.clone() })
                .collect(),
        }
    } else {
        let lines = embedded_lyrics(state, &track, &tags).await.map_or_else(Vec::new, |text| {
            text.lines().map(|line| MusicLyricsLineDto { start_ms: None, value: line.to_string() }).collect()
        });
        MusicLyricsDto { track_id: track_id.to_string(), synced: false, offset_ms: 0, lines }
    };
    Json(dto).into_response()
}

async fn get_lyrics(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    OriginalUri(uri): OriginalUri,
    Path(track_id): Path<String>,
) -> Response {
    match user_read_access(&state, &api_user, &uri).await {
        Ok(access) => lyrics_response(&state, &access, &track_id).await,
        Err(response) => response,
    }
}

async fn admin_get_lyrics(
    State(state): State<Arc<AppState>>,
    claims: Option<Extension<crate::api::auth_middleware::VerifiedClaims>>,
    Path((target_name, track_id)): Path<(String, String)>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    match admin_read_access(&state, &target_name, &admin_issuer_name(claims.as_ref()), &uri).await {
        Ok(access) => lyrics_response(&state, &access, &track_id).await,
        Err(response) => response,
    }
}

/// Unpacks one JSON body, or answers 400 with a fixed code.
#[allow(clippy::result_large_err)]
fn json_body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, Response> {
    body.map(|Json(value)| value).map_err(|_| bad_request("invalid_body"))
}

/// Bound stream URL of one visible track. The token binds the
/// access subject and the track id for the track duration plus
/// 1800 seconds, clamped like the player expects; `format` and
/// `max_bitrate` pass through into the URL unchanged.
fn stream_url_response(state: &AppState, access: &MusicReadAccess, id: &str, params: &Params) -> Response {
    let Some(track) = access.view.track_by_id(id) else { return not_found() };
    let ttl = music_stream_ttl_secs(track.duration_secs.unwrap_or(0));
    let token =
        create_bound_access_token(&state.app_config.access_token_secret, ttl, access.stream_scope, &access.subject, id);
    let mut url = format!(
        "{}/stream/{}?s={}&token={}",
        access.cover.media_base,
        encode_path_segment(id),
        encode_query_value(&access.cover.subject_handle),
        token
    );
    if let Some(issuer) = access.cover.issuer_param.as_deref() {
        use std::fmt::Write as _;
        let _ = write!(url, "&u={}", encode_query_value(issuer));
    }
    for name in ["format", "max_bitrate"] {
        if let Some(value) = params.get(name).filter(|value| !value.is_empty()) {
            use std::fmt::Write as _;
            let _ = write!(url, "&{name}={}", encode_query_value(value));
        }
    }
    Json(MusicStreamUrlDto { url, expires_in: u64::from(ttl) }).into_response()
}

async fn get_stream_url(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    OriginalUri(uri): OriginalUri,
    Path(id): Path<String>,
    Query(params): Query<Params>,
) -> Response {
    match user_read_access(&state, &api_user, &uri).await {
        Ok(access) => stream_url_response(&state, &access, &id, &params),
        Err(response) => response,
    }
}

async fn admin_get_stream_url(
    State(state): State<Arc<AppState>>,
    claims: Option<Extension<crate::api::auth_middleware::VerifiedClaims>>,
    Path((target_name, id)): Path<(String, String)>,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<Params>,
) -> Response {
    match admin_read_access(&state, &target_name, &admin_issuer_name(claims.as_ref()), &uri).await {
        Ok(access) => stream_url_response(&state, &access, &id, &params),
        Err(response) => response,
    }
}

async fn put_star(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path((kind, id)): Path<(String, String)>,
) -> Response {
    set_star_kind(state, api_user, &kind, &id, true).await
}

async fn delete_star(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path((kind, id)): Path<(String, String)>,
) -> Response {
    set_star_kind(state, api_user, &kind, &id, false).await
}

/// Stars or unstars one visible track, album or artist through the
/// Subsonic star handler, so the commit fences match `/rest`.
async fn set_star_kind(state: Arc<AppState>, api_user: ApiUserContext, kind: &str, id: &str, star: bool) -> Response {
    let param_name = match kind {
        "track" => "id",
        "album" => "albumId",
        "artist" => "artistId",
        _ => return bad_request("invalid_kind"),
    };
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let params = subsonic_params(&[(param_name, id)]);
    let request = jwt_subsonic_request(state, &access, &api_user, params);
    let result = if star { ss_star(request).await } else { ss_unstar(request).await };
    match result {
        Ok(_) => Json(serde_json::json!({ "id": id, "kind": kind, "starred": star })).into_response(),
        Err(err) => subsonic_error_response(err),
    }
}

async fn put_rating(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(id): Path<String>,
    body: Result<Json<MusicRatingRequestDto>, JsonRejection>,
) -> Response {
    let body = match json_body(body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if !(0..=5).contains(&body.rating) {
        return bad_request("invalid_rating");
    }
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let rating = body.rating.to_string();
    let params = subsonic_params(&[("id", id.as_str()), ("rating", rating.as_str())]);
    let request = jwt_subsonic_request(state, &access, &api_user, params);
    match ss_set_rating(request).await {
        Ok(_) => Json(serde_json::json!({ "id": id, "rating": body.rating })).into_response(),
        Err(err) => subsonic_error_response(err),
    }
}

/// Answers one failed own-playlist commit: another owner means the
/// caller may not change the playlist (403), no owner means the
/// playlist does not exist (404).
async fn playlist_not_owned_response(state: &Arc<AppState>, id: &str, err: UserStateError) -> Response {
    match err {
        UserStateError::NotFound => {
            if playlist_owner(state, id).await.is_some() {
                forbidden()
            } else {
                not_found()
            }
        }
        other => store_error_response(other),
    }
}

async fn post_playlist(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    OriginalUri(uri): OriginalUri,
    body: Result<Json<MusicPlaylistCreateRequestDto>, JsonRejection>,
) -> Response {
    let body = match json_body(body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if body.name.trim().is_empty() {
        return bad_request("missing_name");
    }
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let ctx = CoverCtx::new(&state, &access, &uri);
    // A source expands into this one create, so a failed expansion
    // or an over-cap source leaves no playlist behind.
    let MusicPlaylistCreateRequestDto { name, mut track_ids, source } = body;
    if let Some(source) = &source {
        let (ids, total) =
            match expand_source_ids(&state, &access, &source.source, &source.id, MAX_PLAYLIST_ENTRIES).await {
                Ok(expanded) => expanded,
                Err(response) => return response,
            };
        if total == 0 {
            return not_found();
        }
        if track_ids.len() + total > MAX_PLAYLIST_ENTRIES {
            return error_response(StatusCode::BAD_REQUEST, "limit");
        }
        track_ids.extend(ids);
    }
    if track_ids.iter().any(|track_id| !access.view.track_visible(track_id)) {
        return not_found();
    }
    // The create commits here directly and answers from the
    // header built inside the commit, so no whole-state clone
    // or protocol payload travels through this handler.
    let view = Arc::clone(&access.view);
    let now = now_ms();
    let result = state
        .subsonic_users
        .update_if_epoch(&access.key, access.epoch, move |data| {
            ensure_name_len(&name)?;
            ensure_playlist_room(data.playlists.len())?;
            ensure_playlist_entries(track_ids.len())?;
            let playlist = PlaylistData {
                id: format!("pl-{}", uuid::Uuid::new_v4()),
                name,
                comment: None,
                public: false,
                created_ms: now,
                changed_ms: now,
                entries: track_ids,
                source_url: None,
                order: data.next_playlist_order,
                revision: 1,
            };
            data.next_playlist_order = data.next_playlist_order.saturating_add(1);
            let header = crate::api::model::PlaylistHeaderInfo::from_playlist(&playlist);
            let summary = playlist_summary(&view, &playlist.entries);
            data.upsert_playlist(playlist);
            Ok((header, summary))
        })
        .await;
    match result {
        Ok((header, summary)) => {
            let dto = playlist_dto_from_header(&access.view, &header, &api_user.user.username, &summary, &ctx);
            (StatusCode::CREATED, Json(dto)).into_response()
        }
        Err(err) => store_error_response(err),
    }
}

/// Stored indices of the visible entries, in playlist order.
/// Visible positions in playlist ops count this list; hidden
/// entries between visible ones keep their stored places.
fn visible_stored_indices(entries: &[String], view: &MusicView) -> Vec<usize> {
    entries.iter().enumerate().filter(|(_, track_id)| view.track_visible(track_id)).map(|(index, _)| index).collect()
}

/// Applies one playlist edit to a working copy. The caller
/// commits the copy only when every edit applied and the entry
/// limit holds, so a rejected batch changes nothing. Source
/// appends arrive resolved to track ids; the handler expands
/// them before this point.
fn apply_playlist_op(
    playlist: &mut PlaylistData,
    op: &MusicPlaylistOp,
    view: &MusicView,
) -> Result<(), UserStateError> {
    match op {
        MusicPlaylistOp::Rename { name } => {
            ensure_name_len(name)?;
            playlist.name.clone_from(name);
        }
        MusicPlaylistOp::SetPublic { public } => playlist.public = *public,
        MusicPlaylistOp::SetComment { comment } => {
            if let Some(comment) = comment {
                ensure_comment_len(comment)?;
            }
            playlist.comment.clone_from(comment);
        }
        MusicPlaylistOp::Append { track_ids } => {
            if track_ids.iter().any(|track_id| !view.track_visible(track_id)) {
                return Err(UserStateError::NotFound);
            }
            playlist.entries.extend(track_ids.iter().cloned());
        }
        MusicPlaylistOp::AppendSource { .. } => return Err(UserStateError::NotFound),
        MusicPlaylistOp::RemoveAt { positions } => {
            let visible = visible_stored_indices(&playlist.entries, view);
            let mut drop: HashSet<usize> = HashSet::with_capacity(positions.len());
            for position in positions {
                let stored = visible.get(*position).ok_or(UserStateError::InvalidPosition)?;
                drop.insert(*stored);
            }
            let old = std::mem::take(&mut playlist.entries);
            playlist.entries = old
                .into_iter()
                .enumerate()
                .filter(|(index, _)| !drop.contains(index))
                .map(|(_, track_id)| track_id)
                .collect();
        }
        MusicPlaylistOp::Move { from, to } => {
            let visible = visible_stored_indices(&playlist.entries, view);
            if *from >= visible.len() || *to >= visible.len() {
                return Err(UserStateError::InvalidPosition);
            }
            if from != to {
                let entry = playlist.entries.remove(visible[*from]);
                let remaining = visible_stored_indices(&playlist.entries, view);
                let insert_at =
                    if *to < remaining.len() { remaining[*to] } else { remaining.last().map_or(0, |index| index + 1) };
                playlist.entries.insert(insert_at, entry);
            }
        }
    }
    Ok(())
}

/// Expands one track source to visible track ids, capped at
/// `cap` ids in source order. The answer also carries the
/// visible total before the cap, so a play start index counts
/// the whole source. An artist source expands to the artist
/// top-tracks ranking (most played first) followed by the
/// remaining visible tracks of the artist's albums in album
/// order, without duplicates. Unknown or invisible sources
/// answer 404. Only the expansion itself is read out of the
/// stored state.
#[allow(clippy::result_large_err)]
async fn expand_source_ids(
    state: &Arc<AppState>,
    access: &MusicAccess,
    source: &str,
    id: &str,
    cap: usize,
) -> Result<(Vec<String>, usize), Response> {
    let view = &access.view;
    let index = view.index();
    let mut ids: Vec<String> = match source {
        "playlist" => {
            let own_entries = read_projection(state, access, |data| {
                data.playlists.iter().find(|playlist| playlist.id == id).map(|playlist| playlist.entries.clone())
            })
            .await?;
            let entries = match own_entries {
                Some(entries) => entries,
                None => match playlist_owner(state, id).await {
                    Some((_, playlist)) if playlist.public => playlist.entries.clone(),
                    _ => return Err(not_found()),
                },
            };
            entries.into_iter().filter(|track_id| view.track_visible(track_id)).collect()
        }
        "album" => {
            let Some(album) = view.album_by_id(id) else { return Err(not_found()) };
            album
                .track_ids
                .iter()
                .filter_map(|position| index.tracks().get(*position))
                .filter(|track| view.track_visible(&track.id))
                .map(|track| track.id.to_string())
                .collect()
        }
        "artist" => {
            let Some(artist) = view.artist_by_id(id) else { return Err(not_found()) };
            read_projection(state, access, |data| {
                let mut ids: Vec<String> = top_track_ids(view, data, id, usize::MAX)
                    .0
                    .into_iter()
                    .map(|track_id| track_id.to_string())
                    .collect();
                let mut seen: HashSet<String> = ids.iter().cloned().collect();
                for album_idx in &artist.album_ids {
                    let Some(album) = view.album_by_index(*album_idx) else { continue };
                    for position in &album.track_ids {
                        let Some(track) = index.tracks().get(*position) else { continue };
                        if !view.track_visible(&track.id) {
                            continue;
                        }
                        let track_id = track.id.to_string();
                        if seen.insert(track_id.clone()) {
                            ids.push(track_id);
                        }
                    }
                }
                ids
            })
            .await?
        }
        "genre" => {
            let wanted = id.trim().to_lowercase();
            let Some(genre) = view.genres().iter().find(|genre| genre.name.to_lowercase() == wanted) else {
                return Err(not_found());
            };
            let song_indices = view.songs_by_genre(genre.name.as_ref(), cap, 0, None);
            let capped: Vec<String> = song_indices
                .iter()
                .filter_map(|position| index.tracks().get(*position))
                .filter(|track| view.track_visible(&track.id))
                .map(|track| track.id.to_string())
                .collect();
            return Ok((capped, genre.song_count));
        }
        _ => return Err(bad_request("invalid_source")),
    };
    let total = ids.len();
    ids.truncate(cap);
    Ok((ids, total))
}

/// Sources expand before any edit applies, so an unknown or
/// empty source stores nothing. The visible total travels with
/// each resolved append: a source larger than the room the
/// playlist leaves answers the limit error instead of
/// truncating silently. A batch without sources reads no state
/// here at all.
#[allow(clippy::result_large_err)]
async fn resolve_playlist_source_ops(
    state: &Arc<AppState>,
    access: &MusicAccess,
    input: Vec<MusicPlaylistOp>,
) -> Result<(Vec<MusicPlaylistOp>, Vec<Option<usize>>), Response> {
    let mut ops: Vec<MusicPlaylistOp> = Vec::with_capacity(input.len());
    let mut source_totals: Vec<Option<usize>> = Vec::with_capacity(input.len());
    let mut retained_source_ids: usize = 0;
    for op in input {
        match op {
            MusicPlaylistOp::AppendSource { source } => {
                if retained_source_ids >= MAX_RETAINED_PLAYLIST_SOURCE_IDS {
                    return Err(error_response(StatusCode::BAD_REQUEST, "limit"));
                }
                let (ids, total) =
                    expand_source_ids(state, access, &source.source, &source.id, MAX_PLAYLIST_ENTRIES).await?;
                if total == 0 {
                    return Err(not_found());
                }
                if retained_source_ids.saturating_add(ids.len()) > MAX_RETAINED_PLAYLIST_SOURCE_IDS {
                    return Err(error_response(StatusCode::BAD_REQUEST, "limit"));
                }
                retained_source_ids += ids.len();
                source_totals.push(Some(total));
                ops.push(MusicPlaylistOp::Append { track_ids: ids });
            }
            other => {
                source_totals.push(None);
                ops.push(other);
            }
        }
    }
    Ok((ops, source_totals))
}

/// Header and visible summary of one applied playlist batch.
type PlaylistBatchAnswer = (crate::api::model::PlaylistHeaderInfo, (usize, u64, Option<String>));

/// Applies one resolved playlist batch on the stored record.
/// One entry backup plus the header scalars are the restore
/// point, so a rejected batch keeps the old name, public flag
/// and entries without cloning the whole playlist twice.
#[allow(clippy::result_large_err)]
fn apply_playlist_batch(
    playlist: &mut PlaylistData,
    ops: &[MusicPlaylistOp],
    source_totals: &[Option<usize>],
    view: &MusicView,
    has_ops: bool,
    now: i64,
) -> Result<PlaylistBatchAnswer, UserStateError> {
    let backup_entries = playlist.entries.clone();
    let backup_name = playlist.name.clone();
    let backup_comment = playlist.comment.clone();
    let backup_public = playlist.public;
    let backup_changed_ms = playlist.changed_ms;
    let backup_revision = playlist.revision;
    let mut apply_error: Option<UserStateError> = None;
    for (op, total) in ops.iter().zip(source_totals.iter()) {
        if let Some(total) = total {
            if playlist.entries.len() + *total > MAX_PLAYLIST_ENTRIES {
                apply_error = Some(UserStateError::limit("limit"));
                break;
            }
        }
        if let Err(err) = apply_playlist_op(playlist, op, view) {
            apply_error = Some(err);
            break;
        }
    }
    if apply_error.is_none() {
        if let Err(err) = ensure_playlist_entries(playlist.entries.len()) {
            apply_error = Some(err);
        }
    }
    if let Some(err) = apply_error {
        playlist.entries = backup_entries;
        playlist.name = backup_name;
        playlist.comment = backup_comment;
        playlist.public = backup_public;
        playlist.changed_ms = backup_changed_ms;
        playlist.revision = backup_revision;
        return Err(err);
    }
    if has_ops {
        playlist.changed_ms = now;
        playlist.bump_revision();
    }
    let header = crate::api::model::PlaylistHeaderInfo::from_playlist(playlist);
    let summary = playlist_summary(view, &playlist.entries);
    Ok((header, summary))
}

async fn post_playlist_ops(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    OriginalUri(uri): OriginalUri,
    Path(id): Path<String>,
    body: Result<Json<MusicPlaylistOpsRequestDto>, JsonRejection>,
) -> Response {
    let body = match json_body(body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if body.ops.len() > MAX_OPS_PER_BATCH {
        return error_response(StatusCode::BAD_REQUEST, "limit");
    }
    for op in &body.ops {
        if let MusicPlaylistOp::Rename { name } = op {
            if name.trim().is_empty() {
                return bad_request("missing_name");
            }
        }
    }
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    // Positional edits count visible positions, so they bind to
    // the catalog view revision their positions were read
    // against; a changed catalog answers superseded before any
    // expansion or edit runs.
    let positional =
        body.ops.iter().any(|op| matches!(op, MusicPlaylistOp::RemoveAt { .. } | MusicPlaylistOp::Move { .. }));
    if positional {
        if let Some(expected_view) = body.view_revision {
            if expected_view != access.view.last_modified_ms() {
                return error_response(StatusCode::CONFLICT, "playlist_superseded");
            }
        }
    }
    let (ops, source_totals) = match resolve_playlist_source_ops(&state, &access, body.ops).await {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let ctx = CoverCtx::new(&state, &access, &uri);
    let view = Arc::clone(&access.view);
    let playlist_id = id.clone();
    let expected_revision = body.revision;
    let has_ops = !ops.is_empty();
    let now = now_ms();
    let playlist_found = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let found_flag = std::sync::Arc::clone(&playlist_found);
    let result = state
        .subsonic_users
        .update_if_epoch(&access.key, access.epoch, move |data| {
            let playlist = data
                .playlists
                .iter_mut()
                .find(|playlist| playlist.id == playlist_id)
                .ok_or(UserStateError::NotFound)?;
            found_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(expected) = expected_revision {
                if expected != playlist.revision {
                    return Err(UserStateError::PlaylistSuperseded);
                }
            }
            let edited = apply_playlist_batch(playlist, &ops, &source_totals, &view, has_ops, now)?;
            data.touch_playlist(&playlist_id);
            Ok(edited)
        })
        .await;
    match result {
        // The answer carries the header only; the track list
        // stays with the paged detail read.
        Ok((header, summary)) => {
            Json(playlist_dto_from_header(&access.view, &header, &api_user.user.username, &summary, &ctx))
                .into_response()
        }
        // A not-found from the batch itself (a track outside the
        // target) answers 404 like the feeds before it; only a
        // playlist outside the caller's own list takes the
        // owner check below.
        Err(UserStateError::NotFound) if playlist_found.load(std::sync::atomic::Ordering::SeqCst) => not_found(),
        Err(err) => playlist_not_owned_response(&state, &id, err).await,
    }
}

async fn delete_playlist(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(id): Path<String>,
) -> Response {
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let params = subsonic_params(&[("id", id.as_str())]);
    let request = jwt_subsonic_request(state, &access, &api_user, params);
    match ss_delete_playlist(request).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => subsonic_error_response(err),
    }
}

/// Matches every source track against the visible catalog on a
/// blocking thread, in source order. The match index comes from
/// the view cache, so catalog and matching work never run on the
/// async executor and a repeat import reuses the built index.
/// Answers the matched catalog id per source track, if any.
#[allow(clippy::result_large_err)]
/// Builds the import DTOs from the blocking match answers, in
/// source order. A matched id that no longer resolves in the
/// view counts as missing, like the inline matcher did.
fn spotify_matched_parts(
    view: &MusicView,
    data: &UserStateData,
    ctx: &CoverCtx,
    tracks: &[SpotifyTrack],
    found_ids: &[Option<String>],
) -> (Vec<MusicSpotifyMatchedDto>, Vec<MusicSpotifyMissingDto>, Vec<String>) {
    let mut matched: Vec<MusicSpotifyMatchedDto> = Vec::new();
    let mut missing: Vec<MusicSpotifyMissingDto> = Vec::new();
    let mut entries: Vec<String> = Vec::new();
    for (source_index, (track, found)) in tracks.iter().zip(found_ids.iter()).enumerate() {
        let catalog_track = found.as_deref().and_then(|id| view.track_by_id(id));
        match catalog_track {
            Some(catalog_track) => {
                entries.push(catalog_track.id.to_string());
                matched.push(MusicSpotifyMatchedDto {
                    track: track_dto(view, data, catalog_track, ctx),
                    index: source_index,
                });
            }
            None => missing.push(MusicSpotifyMissingDto {
                index: source_index,
                title: track.title.clone(),
                artists: track.artists.clone(),
                duration_ms: track.duration_ms,
            }),
        }
    }
    (matched, missing, entries)
}

#[allow(clippy::result_large_err)]
async fn spotify_match_ids(view: Arc<MusicView>, tracks: Arc<[SpotifyTrack]>) -> Result<Vec<Option<String>>, Response> {
    let joined = tokio::task::spawn_blocking(move || {
        let match_index = view.cached_match_index().unwrap_or_else(|| view.match_index());
        tracks.iter().map(|track| match_index.best_match(track).map(|found| found.id)).collect::<Vec<_>>()
    })
    .await;
    match joined {
        Ok(ids) => Ok(ids),
        Err(err) => {
            log::warn!("spotify matching task failed: {err}");
            Err(error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"))
        }
    }
}

/// One valid destination state a Spotify save binds to,
/// observed before the fetch and compared again under the
/// commit lock: one playlist id at one revision, or no
/// playlist for the source yet. A sent destination revision
/// wins over the stored one; a sent revision without a
/// destination id binds to the playlist carrying the source.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SpotifyDestination {
    Bound { playlist_id: String, revision: u64, named: bool },
    Create,
}

/// The classification of the destination observed before the
/// fetch: a valid save plan, or a rejection the endpoint
/// answers before any fetch runs (a named id that is absent,
/// or carries another or no source).
#[derive(Clone, Debug, PartialEq, Eq)]
enum SpotifyDestinationClass {
    Plan(SpotifyDestination),
    Reject,
}

fn spotify_destination_class(
    data: &UserStateData,
    destination_id: Option<&str>,
    destination_revision: Option<u64>,
    source_url: &str,
) -> SpotifyDestinationClass {
    if let Some(destination_id) = destination_id {
        // The named destination is looked up before the fetch with
        // or without a sent revision: an id that never existed
        // rejects either way, and an existing playlist that
        // carries another or no source rejects here too, so a
        // fetch failure can never mask it with a 502. A sent
        // revision stays the commit precondition for a playlist
        // that exists with this source.
        return match data.playlists.iter().find(|playlist| playlist.id == destination_id) {
            Some(playlist) if playlist.source_url.as_deref() == Some(source_url) => {
                SpotifyDestinationClass::Plan(SpotifyDestination::Bound {
                    playlist_id: destination_id.to_string(),
                    revision: destination_revision.unwrap_or(playlist.revision),
                    named: true,
                })
            }
            _ => SpotifyDestinationClass::Reject,
        };
    }
    SpotifyDestinationClass::Plan(
        match data.playlists.iter().find(|playlist| playlist.source_url.as_deref() == Some(source_url)) {
            Some(playlist) => SpotifyDestination::Bound {
                playlist_id: playlist.id.clone(),
                revision: destination_revision.unwrap_or(playlist.revision),
                named: false,
            },
            None => SpotifyDestination::Create,
        },
    )
}

/// Saves one import as a normal playlist under the access incarnation.
/// The save lands only in the destination state observed before
/// the fetch: it creates a playlist only while no playlist
/// carries the source, and replaces entries only in the bound
/// playlist id while that playlist still carries the bound
/// revision. Any other state at commit answers 409 and stores
/// nothing. A named destination carrying another source keeps
/// the mismatch answer; a bound playlist deleted or edited
/// meanwhile answers `playlist_superseded`.
#[allow(clippy::result_large_err)]
async fn save_spotify_playlist(
    state: &Arc<AppState>,
    access: &MusicAccess,
    name: &str,
    source_url: &str,
    entries: Vec<String>,
    destination: SpotifyDestination,
) -> Result<String, Response> {
    let now = now_ms();
    let name = name.to_string();
    let source_url = source_url.to_string();
    let mismatch = std::sync::atomic::AtomicBool::new(false);
    let mismatch_ref = &mismatch;
    let result = state
        .subsonic_users
        .update_if_epoch(&access.key, access.epoch, move |data| match &destination {
            SpotifyDestination::Create => {
                if data.playlists.iter().any(|playlist| playlist.source_url.as_deref() == Some(source_url.as_str())) {
                    return Err(UserStateError::PlaylistSuperseded);
                }
                // Only the create branch uses the submitted name, so
                // only it checks the name length.
                ensure_name_len(&name)?;
                ensure_playlist_room(data.playlists.len())?;
                ensure_playlist_entries(entries.len())?;
                let order = data.next_playlist_order;
                data.next_playlist_order = data.next_playlist_order.saturating_add(1);
                let playlist = PlaylistData {
                    id: format!("pl-{}", uuid::Uuid::new_v4()),
                    name,
                    comment: None,
                    public: false,
                    created_ms: now,
                    changed_ms: now,
                    entries,
                    source_url: Some(source_url),
                    order,
                    revision: 1,
                };
                let playlist_id = playlist.id.clone();
                data.upsert_playlist(playlist);
                Ok(playlist_id)
            }
            SpotifyDestination::Bound { playlist_id, revision, named } => {
                let Some(existing) = data.playlists.iter_mut().find(|playlist| playlist.id == *playlist_id) else {
                    return Err(UserStateError::PlaylistSuperseded);
                };
                if existing.source_url.as_deref() != Some(source_url.as_str()) {
                    if *named {
                        mismatch_ref.store(true, std::sync::atomic::Ordering::SeqCst);
                        return Err(UserStateError::Superseded);
                    }
                    return Err(UserStateError::PlaylistSuperseded);
                }
                if existing.revision != *revision {
                    return Err(UserStateError::PlaylistSuperseded);
                }
                ensure_playlist_entries(entries.len())?;
                let saved_id = existing.id.clone();
                existing.entries = entries;
                existing.changed_ms = now;
                existing.bump_revision();
                data.touch_playlist(&saved_id);
                Ok(saved_id)
            }
        })
        .await;
    if mismatch.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(error_response(StatusCode::CONFLICT, "import_destination_mismatch"));
    }
    result.map_err(store_error_response)
}

/// Imports a public Spotify playlist or album into the music of the
/// requesting user. The link parses first (400 on a bad link), then
/// the per-user limit answers 429, then one embed page fetch runs
/// (502 upstream, too large, or schema changed). Every source track
/// matches against the visible catalog in source order; a preview
/// saves nothing, a save writes a normal playlist (replacing the
/// entries of an earlier import of the same link).
async fn post_spotify_import(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    fetcher: Option<Extension<Arc<dyn SpotifyEmbedFetcher>>>,
    OriginalUri(uri): OriginalUri,
    body: Result<Json<MusicSpotifyImportRequestDto>, JsonRejection>,
) -> Response {
    let body = match json_body(body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let reference = match parse_spotify_link(&body.link) {
        Ok(reference) => reference,
        Err(ParseError::InvalidLink) => return bad_request("invalid_link"),
        Err(ParseError::InvalidId) => return bad_request("invalid_id"),
        Err(ParseError::UnsupportedKind) => return bad_request("unsupported_kind"),
    };
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    if let Err(retry_after_secs) = state.auth.spotify_import_limiter.check(&access.key, Instant::now()) {
        return too_many_requests(retry_after_secs);
    }
    // A save binds to the destination state observed before the
    // fetch and matching run: the named playlist at the sent or
    // stored revision, the source playlist at the sent or stored
    // revision, or no playlist for the source. The commit
    // compares that state again, so an edit, deletion,
    // replacement, or concurrent import landing meanwhile
    // answers 409 instead of being overwritten. The named
    // destination is looked up before the fetch even when a
    // revision was sent, so an unknown id mismatches instead of
    // reading as deleted during the fetch.
    let destination = if body.preview {
        None
    } else {
        let source_url = format!("https://open.spotify.com/{}/{}", reference.kind.as_str(), reference.id);
        let destination_id = body.destination_playlist_id.as_deref();
        let destination_revision = body.destination_revision;
        match read_projection(&state, &access, |data| {
            spotify_destination_class(data, destination_id, destination_revision, &source_url)
        })
        .await
        {
            // An already absent named destination, and one
            // carrying another or no source, mismatch at once,
            // before any fetch can mask them with a 502; the
            // commit keeps its checks for a mid-fetch change.
            Ok(SpotifyDestinationClass::Reject) => {
                return error_response(StatusCode::CONFLICT, "import_destination_mismatch");
            }
            Ok(SpotifyDestinationClass::Plan(plan)) => Some(plan),
            Err(response) => return response,
        }
    };
    let fetcher: Arc<dyn SpotifyEmbedFetcher> = match fetcher {
        Some(Extension(fetcher)) => fetcher,
        None => Arc::new(HttpEmbedFetcher::new(Arc::clone(&state.http_clients))),
    };
    let page = match fetcher.fetch_embed(&embed_url(&reference)).await {
        Ok(page) => page,
        Err(EmbedFetchError::TooLarge) => return error_response(StatusCode::BAD_GATEWAY, "too_large"),
        Err(EmbedFetchError::Upstream) => return error_response(StatusCode::BAD_GATEWAY, "upstream"),
    };
    let Ok(collection) = parse_embed_page(&page) else {
        return error_response(StatusCode::BAD_GATEWAY, "schema_changed");
    };
    let ctx = CoverCtx::new(&state, &access, &uri);
    let view = &access.view;
    let found_ids = match spotify_match_ids(Arc::clone(&access.view), Arc::from(collection.tracks.clone())).await {
        Ok(ids) => ids,
        Err(response) => return response,
    };
    let (matched, missing, entries) = match read_projection(&state, &access, |data| {
        spotify_matched_parts(view, data, &ctx, &collection.tracks, &found_ids)
    })
    .await
    {
        Ok(projected) => projected,
        Err(response) => return response,
    };
    let mut playlist_id: Option<String> = None;
    if !body.preview {
        let source_url = format!("https://open.spotify.com/{}/{}", reference.kind.as_str(), reference.id);
        let fallback_name = format!("Spotify {}", reference.kind.as_str());
        let name = body.playlist_name.filter(|name| !name.is_empty()).unwrap_or_else(|| {
            if collection.name.is_empty() {
                fallback_name
            } else {
                collection.name.clone()
            }
        });
        match save_spotify_playlist(
            &state,
            &access,
            &name,
            &source_url,
            entries,
            destination.unwrap_or(SpotifyDestination::Create),
        )
        .await
        {
            Ok(id) => playlist_id = Some(id),
            Err(response) => return response,
        }
    }
    Json(MusicSpotifyImportResponseDto {
        name: collection.name,
        kind: reference.kind.as_str().to_string(),
        total: collection.tracks.len(),
        found: matched.len(),
        truncated: collection.truncated,
        playlist_id,
        matched,
        missing,
    })
    .into_response()
}

/// Parses the queue paging parameters: `offset` (default 0),
/// `limit` (default 100, maximum 500) and `around=current` for
/// the page that holds the current entry.
#[allow(clippy::result_large_err)]
fn parse_queue_paging(params: &Params) -> Result<(usize, usize, bool), Response> {
    let offset = match params.get("offset") {
        Some(raw) => raw.parse::<usize>().map_err(|_| bad_request("invalid_offset"))?,
        None => 0,
    };
    let limit = match params.get("limit") {
        Some(raw) => {
            let parsed: usize = raw.parse().map_err(|_| bad_request("invalid_limit"))?;
            if parsed == 0 {
                return Err(bad_request("invalid_limit"));
            }
            parsed.min(500)
        }
        None => 100,
    };
    let around_current = match params.get("around") {
        None => false,
        Some(raw) if raw == "current" => true,
        Some(_) => return Err(bad_request("invalid_around")),
    };
    Ok((offset, limit, around_current))
}

/// Visible geometry of one queue page: total visible entries,
/// the visible index of the current entry, the page offset to
/// answer, and the page entries as entry and track ids.
type QueuePage = (usize, Option<usize>, usize, Vec<(u64, std::sync::Arc<str>)>);

/// First pass counts the visible entries and locates the current
/// one without keeping them; second pass collects only the page.
fn queue_page(view: &MusicView, queue: &QueueData, offset: usize, limit: usize, around_current: bool) -> QueuePage {
    let mut total: usize = 0;
    let mut current_index: Option<usize> = None;
    for entry in &queue.entries {
        if view.track_visible(entry.track_id.as_str()) {
            if queue.current_entry_id == Some(entry.entry_id) {
                current_index = Some(total);
            }
            total += 1;
        }
    }
    let page_offset = if around_current { current_index.map_or(offset, |index| index / limit * limit) } else { offset };
    let end = page_offset.saturating_add(limit);
    let mut page: Vec<(u64, std::sync::Arc<str>)> = Vec::new();
    let mut seen: usize = 0;
    for entry in &queue.entries {
        if seen >= end {
            break;
        }
        if let Some(track) = view.track_by_id(entry.track_id.as_str()) {
            if seen >= page_offset {
                page.push((entry.entry_id, std::sync::Arc::clone(&track.id)));
            }
            seen += 1;
        }
    }
    (total, current_index, page_offset, page)
}

async fn get_queue(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<Params>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    let (offset, limit, around_current) = match parse_queue_paging(&params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let ctx = CoverCtx::new(&state, &access, &uri);
    let view = &access.view;
    let projected = match read_projection(&state, &access, |data| {
        let queue = &data.play_queue;
        let (total, current_index, page_offset, page) = queue_page(view, queue, offset, limit, around_current);
        let current_entry_id = if current_index.is_some() { queue.current_entry_id } else { None };
        let position_ms = if current_index.is_some() { queue.position_ms.max(0) } else { 0 };
        let entries: Vec<MusicQueueEntryDto> = page
            .into_iter()
            .filter_map(|(entry_id, track_id)| {
                view.track_by_id(track_id.as_ref())
                    .map(|track| MusicQueueEntryDto { entry_id, track: track_dto(view, data, track, &ctx) })
            })
            .collect();
        (
            queue.revision,
            total,
            current_entry_id,
            current_index,
            position_ms,
            page_offset,
            queue.position_version,
            entries,
        )
    })
    .await
    {
        Ok(projected) => projected,
        Err(response) => return response,
    };
    let (revision, total, current_entry_id, current_index, position_ms, page_offset, position_version, entries) =
        projected;
    let mut header = vec![object_header_field("revision", &revision), object_header_field("total", &total)];
    if let Some(current) = current_entry_id {
        header.push(object_header_field("current_entry_id", &current));
    }
    if let Some(current) = current_index {
        header.push(object_header_field("current_index", &current));
    }
    header.push(object_header_field("position_ms", &position_ms));
    header.push(object_header_field("position_version", &position_version));
    header.push(object_header_field("offset", &page_offset));
    header.push(object_header_field("limit", &limit));
    stream_json_or_bin_object_response(
        accept.as_deref(),
        header,
        vec![object_array_section("entries", entries.into_iter())],
        Vec::new(),
    )
}

async fn put_queue_position(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    body: Result<Json<MusicQueuePositionRequestDto>, JsonRejection>,
) -> Response {
    let body = match json_body(body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if body.position_ms < 0 {
        return bad_request("invalid_position");
    }
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let revision = body.revision;
    let entry_id = body.entry_id;
    let position_ms = body.position_ms;
    let position_version = body.position_version;
    let now = now_ms();
    let conflict_version = Arc::new(std::sync::Mutex::new(None));
    let captured_version = Arc::clone(&conflict_version);
    let result = state
        .subsonic_users
        .update_if_epoch(&access.key, access.epoch, move |data| {
            capture_position_version(&captured_version, data.play_queue.position_version);
            if data.play_queue.revision != revision {
                return Err(UserStateError::Superseded);
            }
            if data.play_queue.position_version != position_version {
                return Err(UserStateError::PositionSuperseded);
            }
            data.set_queue_position(entry_id, position_ms, now, "webui")?;
            Ok(MusicQueuePositionResponseDto {
                revision: data.play_queue.revision,
                entry_id,
                position_ms,
                position_version: data.play_queue.position_version,
            })
        })
        .await;
    match result {
        Ok(dto) => Json(dto).into_response(),
        Err(UserStateError::PositionSuperseded) => {
            queue_conflict_response("position_superseded", captured_position_version(&conflict_version))
        }
        Err(UserStateError::Superseded) => {
            queue_conflict_response("queue_superseded", captured_position_version(&conflict_version))
        }
        Err(err) => store_error_response(err),
    }
}

/// Applies one queue edit to the working copy. Track edits check
/// visibility here, entry edits check existence; the caller
/// commits the copy only when every edit applied.
fn apply_queue_op(
    queue: &mut QueueData,
    op: &MusicQueueOp,
    view: &MusicView,
    created: &mut Vec<u64>,
) -> Result<(), UserStateError> {
    let tracks_visible = |track_ids: &[String]| track_ids.iter().all(|id| view.track_visible(id));
    match op {
        MusicQueueOp::Append { track_ids } => {
            if !tracks_visible(track_ids) {
                return Err(UserStateError::NotFound);
            }
            created.extend(queue.insert_at(queue.entries.len(), track_ids));
        }
        MusicQueueOp::InsertAfter { entry_id, track_ids } => {
            if !tracks_visible(track_ids) {
                return Err(UserStateError::NotFound);
            }
            let at = match entry_id {
                None => 0,
                Some(id) => queue.entry_index(*id).ok_or(UserStateError::Superseded)? + 1,
            };
            created.extend(queue.insert_at(at, track_ids));
        }
        MusicQueueOp::Remove { entry_ids } => queue.remove_entries(entry_ids)?,
        MusicQueueOp::Move { entry_id, after } => queue.move_entry(*entry_id, *after)?,
        MusicQueueOp::Clear => queue.clear_entries(),
        MusicQueueOp::Play { track_ids, start_index } => {
            if !tracks_visible(track_ids) {
                return Err(UserStateError::NotFound);
            }
            queue.clear_entries();
            let ids = queue.insert_at(0, track_ids);
            if let Some(entry_id) = ids.get(*start_index) {
                queue.current_entry_id = Some(*entry_id);
                queue.position_ms = 0;
            }
            created.extend(ids);
        }
        // Source edits expand to track ids in the handler before
        // this point; they never reach the working copy directly.
        MusicQueueOp::AppendSource { .. } | MusicQueueOp::PlaySource { .. } => {
            return Err(UserStateError::NotFound);
        }
        MusicQueueOp::SetCurrent { entry_id, position_ms } => queue.set_current_entry(*entry_id, *position_ms)?,
        MusicQueueOp::RemoveAfter { entry_id } => {
            queue.remove_after(*entry_id)?;
        }
        MusicQueueOp::ShuffleAfter { entry_id, seed } => {
            queue.shuffle_after(*entry_id, *seed)?;
        }
    }
    Ok(())
}

/// One queue edit with its sources already expanded to track
/// ids. Source appends keep every capped id here and truncate
/// against the working queue while the batch applies, so a
/// remove earlier in the same batch frees room a snapshot-based
/// truncation would have missed.
/// Expanded sources of one queue batch, by source kind and id,
/// each with the visible total before the cap.
type SourceExpansionCache = HashMap<(String, String), (Arc<Vec<String>>, usize)>;

enum ResolvedQueueOp {
    AppendSource(Arc<Vec<String>>),
    PlaySource { track_ids: Arc<Vec<String>>, start_index: usize },
    Other(MusicQueueOp),
}

/// Expands one source for one queue batch, sharing the expansion
/// with every later op that names the same source. The retained
/// counter grows by the ids this batch keeps: a new expansion
/// counts once, a shuffle clone counts again. Past the retained
/// bound the batch answers the limit error before further
/// expansions run; an unknown or empty source answers 404.
#[allow(clippy::result_large_err)]
async fn shared_source_expansion(
    state: &Arc<AppState>,
    access: &MusicAccess,
    source: &MusicQueueSourceDto,
    cache: &mut SourceExpansionCache,
    retained: &mut usize,
) -> Result<(Arc<Vec<String>>, usize), Response> {
    let key = (source.source.clone(), source.id.clone());
    if let Some(hit) = cache.get(&key) {
        return Ok(hit.clone());
    }
    if *retained >= MAX_RETAINED_SOURCE_IDS {
        return Err(error_response(StatusCode::BAD_REQUEST, "limit"));
    }
    let (ids, total) = match expand_source_ids(state, access, &source.source, &source.id, MAX_PLAY_QUEUE_ENTRIES).await
    {
        Ok(expanded) => expanded,
        Err(response) => return Err(response),
    };
    if total == 0 {
        return Err(not_found());
    }
    if retained.saturating_add(ids.len()) > MAX_RETAINED_SOURCE_IDS {
        return Err(error_response(StatusCode::BAD_REQUEST, "limit"));
    }
    *retained += ids.len();
    let shared = Arc::new(ids);
    cache.insert(key, (Arc::clone(&shared), total));
    Ok((shared, total))
}

/// The track ids one resolved source op applies: the shared
/// expansion itself, or a shuffled clone when the op shuffles
/// (the clone is retained second copy and counts again).
#[allow(clippy::result_large_err)]
fn materialize_expansion(
    base: &Arc<Vec<String>>,
    shuffle_seed: Option<u64>,
    retained: &mut usize,
) -> Result<Arc<Vec<String>>, Response> {
    match shuffle_seed {
        None => Ok(Arc::clone(base)),
        Some(seed) => {
            if retained.saturating_add(base.len()) > MAX_RETAINED_SOURCE_IDS {
                return Err(error_response(StatusCode::BAD_REQUEST, "limit"));
            }
            *retained += base.len();
            let mut ids = (**base).clone();
            seeded_shuffle(&mut ids, seed);
            Ok(Arc::new(ids))
        }
    }
}

/// Expands the source edits of one queue batch. A batch
/// without source edits reads no state here. A play source caps
/// at the queue limit and then shuffles; its start index counts
/// the capped list. An unknown or empty source, or a start
/// index past the capped expansion, rejects the whole batch
/// before any edit applies.
#[allow(clippy::result_large_err)]
async fn resolve_queue_source_ops(
    state: &Arc<AppState>,
    access: &MusicAccess,
    ops: Vec<MusicQueueOp>,
) -> Result<Vec<ResolvedQueueOp>, Response> {
    let mut resolved: Vec<ResolvedQueueOp> = Vec::with_capacity(ops.len());
    let mut cache: SourceExpansionCache = HashMap::new();
    let mut retained: usize = 0;
    for op in ops {
        match op {
            MusicQueueOp::PlaySource { source } => {
                let (base, _total) = shared_source_expansion(state, access, &source, &mut cache, &mut retained).await?;
                let start = source.start_index.unwrap_or(0);
                if start >= base.len() {
                    return Err(bad_request("invalid_start_index"));
                }
                let ids = materialize_expansion(&base, source.shuffle_seed, &mut retained)?;
                resolved.push(ResolvedQueueOp::PlaySource { track_ids: ids, start_index: start });
            }
            MusicQueueOp::AppendSource { source } => {
                let (base, _total) = shared_source_expansion(state, access, &source, &mut cache, &mut retained).await?;
                let ids = materialize_expansion(&base, source.shuffle_seed, &mut retained)?;
                resolved.push(ResolvedQueueOp::AppendSource(ids));
            }
            other => resolved.push(ResolvedQueueOp::Other(other)),
        }
    }
    Ok(resolved)
}

/// Applies one resolved source edit to the working queue. An
/// append source takes only the room the working queue leaves,
/// so earlier edits in the batch count; a play source replaces
/// the queue with its capped tracks.
fn apply_source_queue_op(
    queue: &mut QueueData,
    op: &ResolvedQueueOp,
    created: &mut Vec<u64>,
) -> Result<(), UserStateError> {
    match op {
        ResolvedQueueOp::AppendSource(track_ids) => {
            let room = MAX_PLAY_QUEUE_ENTRIES.saturating_sub(queue.entries.len());
            let take = room.min(track_ids.len());
            created.extend(queue.insert_at(queue.entries.len(), &track_ids[..take]));
        }
        ResolvedQueueOp::PlaySource { track_ids, start_index } => {
            queue.clear_entries();
            let ids = queue.insert_at(0, track_ids);
            if let Some(entry_id) = ids.get(*start_index) {
                queue.current_entry_id = Some(*entry_id);
                queue.position_ms = 0;
            }
            created.extend(ids);
        }
        ResolvedQueueOp::Other(_) => return Err(UserStateError::NotFound),
    }
    Ok(())
}

async fn post_queue_ops(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    body: Result<Json<MusicQueueOpsRequestDto>, JsonRejection>,
) -> Response {
    let body = match json_body(body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if body.ops.len() > MAX_OPS_PER_BATCH {
        return error_response(StatusCode::BAD_REQUEST, "limit");
    }
    for op in &body.ops {
        match op {
            MusicQueueOp::SetCurrent { position_ms, .. } if *position_ms < 0 => {
                return bad_request("invalid_position");
            }
            MusicQueueOp::Play { track_ids, start_index } => {
                let invalid = (track_ids.is_empty() && *start_index != 0)
                    || (!track_ids.is_empty() && *start_index >= track_ids.len());
                if invalid {
                    return bad_request("invalid_start_index");
                }
            }
            _ => {}
        }
    }
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let ops = match resolve_queue_source_ops(&state, &access, body.ops).await {
        Ok(ops) => ops,
        Err(response) => return response,
    };
    let view = Arc::clone(&access.view);
    let revision = body.revision;
    let position_version = body.position_version;
    let now = now_ms();
    let conflict_version = Arc::new(std::sync::Mutex::new(None));
    let captured_version = Arc::clone(&conflict_version);
    let result = state
        .subsonic_users
        .update_if_epoch(&access.key, access.epoch, move |data| {
            capture_position_version(&captured_version, data.play_queue.position_version);
            if let Some(expected) = revision {
                if expected != data.play_queue.revision {
                    return Err(UserStateError::Superseded);
                }
            }
            let before_current = data.play_queue.current_entry_id;
            let before_position = data.play_queue.position_ms;
            let stored_position_version = data.play_queue.position_version;
            // Edits that always write the current slot, on top of
            // edits that only write it when they remove the
            // current entry (checked against the applied copy).
            let direct_current_write = ops.iter().any(|op| {
                matches!(
                    op,
                    ResolvedQueueOp::PlaySource { .. }
                        | ResolvedQueueOp::Other(
                            MusicQueueOp::SetCurrent { .. } | MusicQueueOp::Play { .. } | MusicQueueOp::Clear,
                        )
                )
            });
            let mut queue = data.play_queue.clone();
            let mut created: Vec<u64> = Vec::new();
            for op in &ops {
                match op {
                    ResolvedQueueOp::Other(other) => apply_queue_op(&mut queue, other, &view, &mut created)?,
                    source_op => apply_source_queue_op(&mut queue, source_op, &mut created)?,
                }
            }
            ensure_queue_entries(queue.entries.len())?;
            let writes_current = direct_current_write
                || queue.current_entry_id != before_current
                || queue.position_ms != before_position;
            if writes_current {
                if position_version != Some(stored_position_version) {
                    return Err(UserStateError::PositionSuperseded);
                }
                queue.bump_position_version();
            }
            if !ops.is_empty() {
                queue.bump_revision();
                queue.changed_ms = now;
                queue.changed_by = "webui".to_string();
            }
            let revision = queue.revision;
            let position_version = queue.position_version;
            data.replace_queue(queue);
            Ok(MusicQueueOpsResponseDto { revision, created_entry_ids: created, position_version })
        })
        .await;
    match result {
        Ok(dto) => Json(dto).into_response(),
        Err(UserStateError::Limit(_)) => error_response(StatusCode::BAD_REQUEST, "limit"),
        Err(UserStateError::PositionSuperseded) => {
            queue_conflict_response("position_superseded", captured_position_version(&conflict_version))
        }
        Err(UserStateError::Superseded) => {
            queue_conflict_response("queue_superseded", captured_position_version(&conflict_version))
        }
        Err(err) => store_error_response(err),
    }
}

/// Owns one admitted named submission claim. Dropping it without
/// a confirm releases the claim, so a handler future dropped in
/// the scrobble await (a client disconnect) frees the attempt for
/// its retry; a landed play confirms instead, so no retry can
/// count it twice. The claim token binds the guard to the exact
/// claim admission took: a successor claim under a recreated
/// key never settles through this guard.
struct PlaybackClaimGuard {
    store: Arc<SubsonicUserState>,
    key: String,
    track_id: String,
    playback_id: String,
    claim_token: u64,
    armed: bool,
}

impl PlaybackClaimGuard {
    fn new(store: Arc<SubsonicUserState>, key: &str, track_id: &str, playback_id: String, claim_token: u64) -> Self {
        Self { store, key: key.to_string(), track_id: track_id.to_string(), playback_id, claim_token, armed: true }
    }

    fn confirm(mut self) {
        self.store.confirm_web_playback_recorded(&self.key, &self.track_id, Some(&self.playback_id), self.claim_token);
        self.armed = false;
    }
}

impl Drop for PlaybackClaimGuard {
    fn drop(&mut self) {
        if self.armed {
            self.store.release_web_playback_recording(
                &self.key,
                &self.track_id,
                Some(&self.playback_id),
                self.claim_token,
            );
        }
    }
}

async fn post_now_playing(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(id): Path<String>,
    body: Result<Json<MusicScrobbleRequestDto>, JsonRejection>,
) -> Response {
    report_play(state, api_user, &id, body, false).await
}

/// Renews the evidence of one named playback attempt for a
/// retained retry. It never publishes now playing: the now
/// playing row and the provider hook stay with the track that is
/// playing now. Answers the renewed attempt id, or an empty
/// object when the budget is spent or the id is bound to another
/// track's live attempt.
async fn post_playback_refresh(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    body: Result<Json<MusicPlaybackRefreshRequestDto>, JsonRejection>,
) -> Response {
    let body = match json_body(body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    if !access.view.track_visible(&body.track_id) {
        return not_found();
    }
    let Some(playback_id) = web_playback_id(Some(&body.playback_id)) else {
        return Json(serde_json::json!({})).into_response();
    };
    let now = now_ms();
    if !state.subsonic_users.spend_web_report_budget(&access.key) {
        return Json(serde_json::json!({})).into_response();
    }
    let duration = access.view.track_by_id(&body.track_id).and_then(|track| track.duration_secs);
    if state.subsonic_users.refresh_web_playback(&access.key, &body.track_id, &playback_id, duration, now) {
        Json(MusicNowPlayingResponseDto { playback_id: Some(playback_id) }).into_response()
    } else {
        Json(serde_json::json!({})).into_response()
    }
}

async fn post_scrobble(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(id): Path<String>,
    body: Result<Json<MusicScrobbleRequestDto>, JsonRejection>,
) -> Response {
    report_play(state, api_user, &id, body, true).await
}

/// One play report through the Subsonic scrobble handler: a
/// submission counts the play, a now-playing note does not.
async fn report_play(
    state: Arc<AppState>,
    api_user: ApiUserContext,
    id: &str,
    body: Result<Json<MusicScrobbleRequestDto>, JsonRejection>,
    submission: bool,
) -> Response {
    let body = match json_body(body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    // Web reports pass the per-user admission bound before they
    // can touch the shared provider queues: a submission needs
    // live evidence of the same user and track, bound to its
    // playback attempt when one is named, and every admitted
    // report spends from the per-minute budget. A dropped
    // submission answers recorded false and enqueues nothing,
    // so its caller can refresh the evidence and retry. A retry
    // naming an attempt whose play already landed answers
    // recorded true and enqueues nothing, so a lost response
    // cannot count or forward the play twice; the recorded
    // history carries the playback id, so that answer holds
    // after the live evidence expired, was evicted, or the
    // process restarted, for as long as the play sits in the
    // bounded history. A dropped now-playing note answers empty
    // and registers no attempt. An invisible track skips
    // admission so the handler below keeps its not-found answer.
    let visible = access.view.track_visible(id);
    let now = now_ms();
    let named_id = web_playback_id(body.playback_id.as_deref());
    if submission && visible {
        if let Some(playback_id) = &named_id {
            match state.subsonic_users.has_recorded_web_playback(&access.key, access.epoch, id, playback_id).await {
                Ok(true) => return Json(MusicScrobbleResponseDto { recorded: true }).into_response(),
                Ok(false) => {}
                Err(err) => return store_error_response(err),
            }
        }
    }
    let mut admission = WebPlayAdmission::Dropped;
    let mut admission_claim_token = 0_u64;
    if visible {
        (admission, admission_claim_token) = state.subsonic_users.admit_web_play_report_with_claim(
            &access.key,
            id,
            submission,
            named_id.as_deref(),
            now,
        );
        match admission {
            WebPlayAdmission::AlreadyRecorded => {
                return Json(MusicScrobbleResponseDto { recorded: true }).into_response();
            }
            WebPlayAdmission::Dropped => {
                return if submission {
                    Json(MusicScrobbleResponseDto { recorded: false }).into_response()
                } else {
                    Json(serde_json::json!({})).into_response()
                };
            }
            WebPlayAdmission::Admitted => {}
        }
    }
    // An admitted now-playing note registers or refreshes its
    // playback attempt, so a resume after a long pause evidences
    // again before the qualifying submission. A live id bound to
    // another track registers nothing and publishes nothing.
    let attempt_id = if visible && !submission {
        let duration = access.view.track_by_id(id).and_then(|track| track.duration_secs);
        Some(state.subsonic_users.register_web_playback(&access.key, id, body.playback_id.as_deref(), duration, now))
    } else {
        None
    };
    if attempt_id.as_deref() == Some("") {
        return Json(serde_json::json!({})).into_response();
    }
    let submission_value = if submission { "true" } else { "false" };
    let time = body.time_ms.map(|time_ms| time_ms.to_string());
    let mut pairs: Vec<(&str, &str)> =
        vec![("id", id), ("submission", submission_value), ("c", WEB_PLAYER_CLIENT_NAME)];
    if let Some(time) = &time {
        pairs.push(("time", time.as_str()));
    }
    if submission {
        if let Some(playback_id) = &named_id {
            pairs.push(("playback_id", playback_id.as_str()));
        }
    }
    let params = subsonic_params(&pairs);
    let request = jwt_subsonic_request(Arc::clone(&state), &access, &api_user, params);
    // The guard releases the claim when this handler stops before
    // the play lands; a landed play confirms it below.
    let mut claim_guard = if submission && admission == WebPlayAdmission::Admitted {
        named_id.as_ref().map(|playback_id| {
            PlaybackClaimGuard::new(
                Arc::clone(&state.subsonic_users),
                &access.key,
                id,
                playback_id.clone(),
                admission_claim_token,
            )
        })
    } else {
        None
    };
    match ss_scrobble(request).await {
        Ok(_) => {
            if submission {
                // Consume the claimed attempt only after its play
                // landed, so a failed submission stays retryable
                // and a landed one answers recorded on every retry.
                if let Some(guard) = claim_guard.take() {
                    guard.confirm();
                }
                Json(MusicScrobbleResponseDto { recorded: true }).into_response()
            } else {
                Json(MusicNowPlayingResponseDto { playback_id: attempt_id }).into_response()
            }
        }
        Err(err) => subsonic_error_response(err),
    }
}

/// One media error with the media response headers. Stream and
/// cover responses never cache publicly and never send the token
/// URL as a referrer.
fn media_error(status: StatusCode, code: &str) -> Response {
    let mut response = error_response(status, code);
    let headers = response.headers_mut();
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private"));
    response
}

/// One Subsonic media handler error as a media error: not found
/// 404, not authorized 403, bad parameters 400.
fn media_subsonic_error(err: SubsonicError) -> Response {
    let SubsonicError { code, message, .. } = err;
    if code == SubsonicErrorCode::NotFound.code() {
        media_error(StatusCode::NOT_FOUND, "not_found")
    } else if code == SubsonicErrorCode::NotAuthorized.code() {
        media_error(StatusCode::FORBIDDEN, "forbidden")
    } else if code == SubsonicErrorCode::MissingParameter.code() {
        media_error(StatusCode::BAD_REQUEST, "missing_parameter")
    } else {
        log::warn!("music media handler rejected the request: {}", sanitize_sensitive_info(&message));
        media_error(StatusCode::BAD_REQUEST, "invalid_request")
    }
}

/// Percent-decodes one URI path segment. Query decoding differs:
/// a plus in a path segment stays a plus.
fn decode_path_segment(segment: &str) -> String {
    if !segment.is_ascii() {
        return segment.to_string();
    }
    let bytes = segment.as_bytes();
    let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = &segment[index + 1..index + 3];
            if hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    decoded.push(byte);
                    index += 3;
                    continue;
                }
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Whether one value has the shape of a subject handle: 32
/// lowercase hex chars. Anything else never reaches the lookup.
fn valid_subject_handle(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// The user a media token resolves to, with the target view of the
/// token subject. The subject is the music state key, so only an
/// account that still holds that key can match; a deleted and
/// recreated account with a new key has a new handle and never
/// verifies its old tokens.
struct MediaUser {
    user: SubsonicUser,
    view: Arc<MusicView>,
}

#[allow(clippy::result_large_err)]
async fn resolve_media_user(
    state: &Arc<AppState>,
    handle: &str,
    token: &str,
    token_scope: &str,
    resource: &str,
    headers: &HeaderMap,
    addr: SocketAddr,
) -> Result<MediaUser, Response> {
    let Some((key, username)) = state.subsonic_users.account_for_handle(handle) else {
        return Err(media_error(StatusCode::UNAUTHORIZED, "unauthorized"));
    };
    let secret = &state.app_config.access_token_secret;
    if !verify_bound_access_token(token, secret, token_scope, &key, resource) {
        return Err(media_error(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    let Some((credentials, target)) = state.app_config.get_target_for_username(&username) else {
        return Err(media_error(StatusCode::FORBIDDEN, "forbidden"));
    };
    if credentials.music_state_key().as_ref() != Some(&key) {
        return Err(media_error(StatusCode::FORBIDDEN, "forbidden"));
    }
    // The token proved the subject; the account itself must still
    // be allowed, with the same checks the Subsonic stream uses.
    // The Player API check is the predicate the authenticated
    // issuance routes run, so a revoked Player API access stops
    // redemption of already issued URLs as well.
    let loaded = state.app_config.config.load();
    let player_api_allowed = can_api_user_access(loaded.web_ui.as_ref(), &credentials, ApiUserAccess::PlayerApi);
    if credentials.permission_denied(&state.app_config) || !player_api_allowed || !credentials.player_features.music {
        return Err(media_error(StatusCode::FORBIDDEN, "forbidden"));
    }
    let fingerprint = Fingerprint::from_headers_and_addr(headers, addr);
    let checked = fingerprint.trusted_ip.map_or_else(String::new, |ip| ip.to_string());
    let shown = if checked.is_empty() { "unknown" } else { checked.as_str() };
    let policy = state.app_config.get_geoip_unavailable_policy();
    match evaluate_network_access(&credentials, &checked, &state.geoip, policy) {
        NetworkAccessDecision::Allowed => {}
        NetworkAccessDecision::AllowedGeoIpUnavailable => {
            log_network_access_allowed_geoip_unavailable(&credentials.username, shown);
        }
        NetworkAccessDecision::Denied(reason) => {
            log_network_access_denied(&credentials.username, shown, reason.as_str());
            return Err(media_error(StatusCode::FORBIDDEN, "forbidden"));
        }
    }
    if state.subsonic_users.blocked_usernames_for_key(&key).is_some() {
        log::warn!(
            "music media token denied for '{}': accounts share the music key",
            sanitize_sensitive_info(&credentials.username)
        );
        return Err(media_error(StatusCode::FORBIDDEN, "forbidden"));
    }
    let epoch = state.subsonic_users.epoch(&key);
    let index = state.music_index.load();
    let view = state.music_view(&target.name, index).await;
    let user = SubsonicUser { username: credentials.username.clone(), credentials, target, key, epoch };
    Ok(MediaUser { user, view })
}

/// The username admin playback streams count under. It names no
/// configured account, so it never collides with a user session.
const ADMIN_MUSIC_USERNAME: &str = "tuliprox-admin-music";

/// The `s`, `u` and `token` values of one admin media request:
/// the target name, the issuing username (local sentinel when
/// absent) and the bound token. Target names carry no length
/// cap here; the config accepts what it accepts and the lookup
/// below answers for unknown names.
fn admin_media_params(query: &SubsonicParams) -> Option<(String, String, String)> {
    let target_name = query.get("s").filter(|value| !value.is_empty())?.to_string();
    let issuer = query
        .get("u")
        .filter(|value| !value.is_empty())
        .map_or_else(|| ADMIN_LOCAL_ISSUER.to_string(), ToString::to_string);
    let token = query.get("token").filter(|token| !token.is_empty())?.to_string();
    Some((target_name, issuer, token))
}

/// Whether the issuing web user still exists and still holds the
/// playlist read permission the admin routes required at mint
/// time. Local-mode tokens (no account) skip the recheck.
fn admin_issuer_still_allowed(state: &AppState, issuer: &str) -> bool {
    use shared::model::permission::Permission;
    if issuer == ADMIN_LOCAL_ISSUER {
        return true;
    }
    // Only the authenticated issuer kind follows the live account
    // checks; any other bare issuer string fails closed.
    let Some(username) = issuer.strip_prefix("user:") else {
        return false;
    };
    let loaded = state.app_config.config.load();
    if let Some(live) = loaded
        .web_ui
        .as_ref()
        .and_then(|ui| ui.auth.as_ref())
        .and_then(|auth| auth.resolve_permissions_if_known(username))
    {
        return live.contains(Permission::PlaylistRead);
    }
    match state.app_config.get_user_credentials(username) {
        Some(credentials) => {
            !credentials.permission_denied(&state.app_config)
                && tuliprox_core::model::api_user_permissions(&credentials.player_features)
                    .contains(Permission::PlaylistRead)
        }
        None => false,
    }
}

/// Resolves one admin media token to the synthetic admin user of
/// its target. The token binds the admin subject of the target
/// and issuer plus the resource under an admin scope, so a user
/// token never verifies here and an admin token never verifies
/// on the user media routes. A revoked or deleted issuer fails
/// the live permission recheck.
#[allow(clippy::result_large_err)]
async fn resolve_admin_media_user(
    state: &Arc<AppState>,
    target_name: &str,
    issuer: &str,
    token: &str,
    token_scope: &str,
    resource: &str,
) -> Result<MediaUser, Response> {
    let subject = admin_music_subject(target_name, issuer);
    let secret = &state.app_config.access_token_secret;
    if !verify_bound_access_token(token, secret, token_scope, &subject, resource) {
        return Err(media_error(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    if !admin_issuer_still_allowed(state, issuer) {
        return Err(media_error(StatusCode::FORBIDDEN, "forbidden"));
    }
    let Some(target) = state.app_config.sources.load().get_target_by_name(target_name).cloned() else {
        return Err(media_error(StatusCode::FORBIDDEN, "forbidden"));
    };
    if !state.app_config.target_has_music(target_name) {
        return Err(media_error(StatusCode::FORBIDDEN, "forbidden"));
    }
    let mut credentials = tuliprox_core::model::ProxyUserCredentials::default();
    credentials.username = ADMIN_MUSIC_USERNAME.to_string();
    credentials.max_connections = 10_000;
    credentials.player_features = tuliprox_core::model::PlayerFeatures { music: true, ..Default::default() };
    let credentials = Arc::new(credentials);
    let index = state.music_index.load();
    let view = state.music_view(target_name, index).await;
    let user = SubsonicUser { username: ADMIN_MUSIC_USERNAME.to_string(), credentials, target, key: subject, epoch: 0 };
    Ok(MediaUser { user, view })
}

/// Reads the parts the media routes need from the raw request,
/// like the Subsonic dispatch does: headers, peer address and the
/// media id as the last path segment.
fn media_parts(parts: &axum::http::request::Parts) -> (String, SubsonicParams, HeaderMap, Fingerprint, Method) {
    let addr = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map_or_else(|| SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0), |info| info.0);
    let fingerprint = Fingerprint::from_headers_and_addr(&parts.headers, addr);
    let params = SubsonicParams::from_query_and_body(parts.uri.query(), None);
    let id = decode_path_segment(parts.uri.path().rsplit('/').next().unwrap_or_default());
    (id, params, parts.headers.clone(), fingerprint, parts.method.clone())
}

/// The radio access of one request: the music key checks of
/// music access without the catalog view gate, because a target
/// can carry stations while its music view is empty.
#[allow(clippy::result_large_err)]
fn resolve_radio_access(
    state: &AppState,
    api_user: &ApiUserContext,
) -> Result<(String, Arc<tuliprox_core::model::ConfigTarget>), Response> {
    if !api_user.user.player_features.music {
        return Err(music_not_available());
    }
    let key = api_user.user.music_state_key().ok_or_else(music_not_available)?;
    if state.subsonic_users.blocked_usernames_for_key(&key).is_some() {
        return Err(music_not_available());
    }
    Ok((key, Arc::clone(&api_user.target)))
}

/// Stations visible in the user target, each with its bound browser
/// stream URL and current track when the playout covers now.
async fn radio_response(
    state: &AppState,
    target: &tuliprox_core::model::ConfigTarget,
    subject: &str,
    subject_param: &str,
    issuer_param: Option<&str>,
    token_scope: &str,
    uri: &Uri,
) -> Response {
    let ttl = music_stream_ttl_secs(1800);
    let mut stations = Vec::new();
    for visible in crate::api::model::visible_radio_stations(&state.app_config, target).await {
        let token =
            create_bound_access_token(&state.app_config.access_token_secret, ttl, token_scope, subject, &visible.id);
        let issuer = issuer_param.map_or_else(String::new, |issuer| format!("&u={}", encode_query_value(issuer)));
        let stream_url = format!(
            "{}/radio/{}?s={}&token={}{}",
            media_base_from_path(uri.path()),
            encode_path_segment(&visible.id),
            encode_query_value(subject_param),
            token,
            issuer
        );
        let now_playing = state.radio.now_playing(state, &visible.id).await;
        stations.push(MusicRadioStationDto {
            id: visible.id,
            name: visible.name,
            logo: visible.logo,
            now_playing,
            stream_url,
        });
    }
    Json(stations).into_response()
}

async fn get_radio(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    OriginalUri(uri): OriginalUri,
) -> Response {
    let (key, target) = match resolve_radio_access(&state, &api_user) {
        Ok(access) => access,
        Err(response) => return response,
    };
    let subject_handle = tuliprox_core::model::music_state_subject_handle(&key);
    radio_response(&state, &target, &key, &subject_handle, None, scope::RADIO_STREAM, &uri).await
}

async fn admin_get_radio(
    State(state): State<Arc<AppState>>,
    claims: Option<Extension<crate::api::auth_middleware::VerifiedClaims>>,
    Path(target_name): Path<String>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if !state.app_config.target_has_music(&target_name) {
        return music_not_available();
    }
    let Some(target) = state.app_config.sources.load().get_target_by_name(&target_name).cloned() else {
        return music_not_available();
    };
    let issuer = admin_issuer_name(claims.as_ref());
    let subject = admin_music_subject(&target_name, &issuer);
    radio_response(&state, &target, &subject, &target_name, Some(&issuer), scope::ADMIN_RADIO_STREAM, &uri).await
}

/// Serves one station through the local radio path for a bound
/// token: the token proves the user key and station, the target
/// visibility check follows, then the listener counts as a user
/// stream like every other live route.
async fn media_radio(state: Arc<AppState>, req: Request<Body>) -> Response {
    let (parts, _body) = req.into_parts();
    let (id, query, headers, fingerprint, method) = media_parts(&parts);
    let Some(handle) = query.get("s").filter(|handle| valid_subject_handle(handle)).map(str::to_string) else {
        return media_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let Some(token) = query.get("token").filter(|token| !token.is_empty()).map(str::to_string) else {
        return media_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let addr = fingerprint.addr;
    let resolved = match resolve_media_user(&state, &handle, &token, scope::RADIO_STREAM, &id, &headers, addr).await {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    serve_media_radio(state, resolved, &id, headers, fingerprint, method).await
}

async fn admin_media_radio(state: Arc<AppState>, req: Request<Body>) -> Response {
    let (parts, _body) = req.into_parts();
    let (id, query, headers, fingerprint, method) = media_parts(&parts);
    let Some((target_name, issuer, token)) = admin_media_params(&query) else {
        return media_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let resolved =
        match resolve_admin_media_user(&state, &target_name, &issuer, &token, scope::ADMIN_RADIO_STREAM, &id).await {
            Ok(resolved) => resolved,
            Err(response) => return response,
        };
    serve_media_radio(state, resolved, &id, headers, fingerprint, method).await
}

async fn serve_media_radio(
    state: Arc<AppState>,
    resolved: MediaUser,
    id: &str,
    headers: HeaderMap,
    fingerprint: Fingerprint,
    method: Method,
) -> Response {
    let visible = crate::api::model::visible_radio_stations(&state.app_config, &resolved.user.target).await;
    let Some(station) = visible.into_iter().find(|station| station.id == id) else {
        return media_error(StatusCode::FORBIDDEN, "forbidden");
    };
    let mut response = crate::api::api_utils::serve_visible_radio_station(
        &state,
        &resolved.user.target,
        &resolved.user.credentials,
        &station,
        &headers,
        &fingerprint,
        &method,
    )
    .await;
    // Token route answers follow the stream and cover media
    // headers: no referrer leaks the bound token URL, and the
    // cache stays private.
    let response_headers = response.headers_mut();
    response_headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    if !response_headers.contains_key(header::CACHE_CONTROL) {
        response_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    }
    response
}

/// Builds the Subsonic request of one resolved media user.
fn media_request(
    state: Arc<AppState>,
    resolved: MediaUser,
    params: SubsonicParams,
    headers: HeaderMap,
    fingerprint: Fingerprint,
    method: Method,
) -> SubsonicRequest {
    let index = resolved.view.index_arc();
    SubsonicRequest {
        state,
        params,
        web_adapter: false,
        user: Some(resolved.user),
        index,
        view: resolved.view,
        headers,
        fingerprint,
        method,
    }
}

async fn media_stream(state: Arc<AppState>, req: Request<Body>) -> Response {
    let (parts, _body) = req.into_parts();
    let (id, query, headers, fingerprint, method) = media_parts(&parts);
    let Some(handle) = query.get("s").filter(|handle| valid_subject_handle(handle)).map(str::to_string) else {
        return media_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let Some(token) = query.get("token").filter(|token| !token.is_empty()).map(str::to_string) else {
        return media_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let addr = fingerprint.addr;
    let resolved = match resolve_media_user(&state, &handle, &token, scope::MUSIC_STREAM, &id, &headers, addr).await {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    serve_media_stream(state, resolved, &id, &query, headers, fingerprint, method).await
}

async fn admin_media_stream(state: Arc<AppState>, req: Request<Body>) -> Response {
    let (parts, _body) = req.into_parts();
    let (id, query, headers, fingerprint, method) = media_parts(&parts);
    let Some((target_name, issuer, token)) = admin_media_params(&query) else {
        return media_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let resolved =
        match resolve_admin_media_user(&state, &target_name, &issuer, &token, scope::ADMIN_MUSIC_STREAM, &id).await {
            Ok(resolved) => resolved,
            Err(response) => return response,
        };
    serve_media_stream(state, resolved, &id, &query, headers, fingerprint, method).await
}

async fn serve_media_stream(
    state: Arc<AppState>,
    resolved: MediaUser,
    id: &str,
    query: &SubsonicParams,
    headers: HeaderMap,
    fingerprint: Fingerprint,
    method: Method,
) -> Response {
    if resolved.view.index().track(id).is_none() {
        return media_error(StatusCode::NOT_FOUND, "not_found");
    }
    if resolved.view.track_by_id(id).is_none() {
        return media_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let format = query.get("format").map(str::to_string);
    let max_bitrate = query.get("max_bitrate").map(str::to_string);
    let time_offset = query.get("time_offset").map(str::to_string);
    let mut pairs: Vec<(&str, &str)> = vec![("id", id)];
    if let Some(format) = &format {
        pairs.push(("format", format.as_str()));
    }
    if let Some(max_bitrate) = &max_bitrate {
        pairs.push(("maxBitRate", max_bitrate.as_str()));
    }
    if let Some(time_offset) = &time_offset {
        pairs.push(("timeOffset", time_offset.as_str()));
    }
    let params = subsonic_params(&pairs);
    let transcoding_enabled = state.app_config.config.load().subsonic.as_ref().is_none_or(|config| config.transcoding);
    let request = media_request(state, resolved, params, headers, fingerprint, method);
    match media::stream_with_transcoding_enabled(request, transcoding_enabled).await {
        Ok(mut response) => {
            apply_stream_media_headers(&mut response);
            response
        }
        Err(err) => media_subsonic_error(err),
    }
}

/// Media headers of one stream answer: no referrer, and the cache
/// policy of the Subsonic media handler kept as it stands unless
/// the answer carries none.
fn apply_stream_media_headers(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    if !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private"));
    }
}

async fn media_cover(state: Arc<AppState>, req: Request<Body>) -> Response {
    let (parts, _body) = req.into_parts();
    let (id, query, headers, fingerprint, method) = media_parts(&parts);
    let Some(handle) = query.get("s").filter(|handle| valid_subject_handle(handle)).map(str::to_string) else {
        return media_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let Some(token) = query.get("token").filter(|token| !token.is_empty()).map(str::to_string) else {
        return media_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let addr = fingerprint.addr;
    let resolved = match resolve_media_user(&state, &handle, &token, scope::MUSIC_COVER, &id, &headers, addr).await {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    serve_media_cover(state, resolved, &id, &query, headers, fingerprint, method).await
}

async fn admin_media_cover(state: Arc<AppState>, req: Request<Body>) -> Response {
    let (parts, _body) = req.into_parts();
    let (id, query, headers, fingerprint, method) = media_parts(&parts);
    let Some((target_name, issuer, token)) = admin_media_params(&query) else {
        return media_error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let resolved =
        match resolve_admin_media_user(&state, &target_name, &issuer, &token, scope::ADMIN_MUSIC_COVER, &id).await {
            Ok(resolved) => resolved,
            Err(response) => return response,
        };
    serve_media_cover(state, resolved, &id, &query, headers, fingerprint, method).await
}

async fn serve_media_cover(
    state: Arc<AppState>,
    resolved: MediaUser,
    id: &str,
    query: &SubsonicParams,
    headers: HeaderMap,
    fingerprint: Fingerprint,
    method: Method,
) -> Response {
    let index = resolved.view.index();
    let known =
        index.album(id).is_some() || index.artist(id).is_some() || index.track(id).is_some() || index.dir(id).is_some();
    if !known {
        return media_error(StatusCode::NOT_FOUND, "not_found");
    }
    let visible = resolved.view.album_by_id(id).is_some()
        || resolved.view.artist_by_id(id).is_some()
        || resolved.view.track_by_id(id).is_some()
        || resolved.view.dir_by_id(id).is_some();
    if !visible {
        return media_error(StatusCode::FORBIDDEN, "forbidden");
    }
    let size = query.get("size").map(str::to_string);
    let mut pairs: Vec<(&str, &str)> = vec![("id", id)];
    if let Some(size) = &size {
        pairs.push(("size", size.as_str()));
    }
    let params = subsonic_params(&pairs);
    let request = media_request(state, resolved, params, headers, fingerprint, method);
    match media::get_cover_art(request).await {
        Ok(mut response) => {
            let headers = response.headers_mut();
            headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, max-age=900"));
            response
        }
        Err(err) => media_subsonic_error(err),
    }
}

/// Registers the bound-token media routes on the given router.
/// The routes carry `/music/...` and sit under the API prefix in
/// the public (no JWT) router of the v1 API.
pub fn music_media_api_register(router: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    router
        .route(
            "/music/stream/{id}",
            axum::routing::on(
                MethodFilter::GET.or(MethodFilter::HEAD),
                |state: State<Arc<AppState>>, req: Request<Body>| async move { media_stream(state.0, req).await },
            ),
        )
        .route(
            "/music/cover/{id}",
            axum::routing::on(
                MethodFilter::GET.or(MethodFilter::HEAD),
                |state: State<Arc<AppState>>, req: Request<Body>| async move { media_cover(state.0, req).await },
            ),
        )
        .route(
            "/music/radio/{id}",
            axum::routing::on(
                MethodFilter::GET.or(MethodFilter::HEAD),
                |state: State<Arc<AppState>>, req: Request<Body>| async move { media_radio(state.0, req).await },
            ),
        )
        .route(
            "/admin-music/stream/{id}",
            axum::routing::on(
                MethodFilter::GET.or(MethodFilter::HEAD),
                |state: State<Arc<AppState>>, req: Request<Body>| async move { admin_media_stream(state.0, req).await },
            ),
        )
        .route(
            "/admin-music/cover/{id}",
            axum::routing::on(
                MethodFilter::GET.or(MethodFilter::HEAD),
                |state: State<Arc<AppState>>, req: Request<Body>| async move { admin_media_cover(state.0, req).await },
            ),
        )
        .route(
            "/admin-music/radio/{id}",
            axum::routing::on(
                MethodFilter::GET.or(MethodFilter::HEAD),
                |state: State<Arc<AppState>>, req: Request<Body>| async move { admin_media_radio(state.0, req).await },
            ),
        )
}

/// The read-only admin music routes of one target, without the
/// nest and without the permission layer. The register functions
/// below add both.
/// Cache header of the music JSON answers: they carry bound
/// stream and cover URLs per caller and never share a cache.
async fn private_no_store(mut response: Response) -> Response {
    let headers = response.headers_mut();
    if !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    }
    response
}

fn admin_music_api_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/{target_name}/home", axum::routing::get(admin_get_home))
        .route("/{target_name}/albums", axum::routing::get(admin_get_albums))
        .route("/{target_name}/albums/{id}", axum::routing::get(admin_get_album))
        .route("/{target_name}/artists", axum::routing::get(admin_get_artists))
        .route("/{target_name}/artists/{id}", axum::routing::get(admin_get_artist))
        .route("/{target_name}/songs", axum::routing::get(admin_get_songs))
        .route("/{target_name}/genres", axum::routing::get(admin_get_genres))
        .route("/{target_name}/genres/{name}", axum::routing::get(admin_get_genre))
        .route("/{target_name}/playlists", axum::routing::get(admin_get_playlists))
        .route("/{target_name}/playlists/{id}", axum::routing::get(admin_get_playlist))
        .route("/{target_name}/search", axum::routing::get(admin_get_search))
        .route("/{target_name}/lyrics/{track_id}", axum::routing::get(admin_get_lyrics))
        .route("/{target_name}/radio", axum::routing::get(admin_get_radio))
        .route("/{target_name}/tracks/{id}/stream-url", axum::routing::get(admin_get_stream_url))
        .layer(axum::middleware::map_response(private_no_store))
}

/// Registers the admin music routes under `/admin/music` without
/// an auth layer, for the setup with web authentication off.
pub fn admin_music_api_register(router: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    router.nest("/admin/music", admin_music_api_router())
}

/// Registers the admin music routes under `/admin/music` behind
/// the playlist read permission, like the playlist explorer.
pub fn admin_music_api_register_with_permissions(app_state: &Arc<AppState>) -> Router<Arc<AppState>> {
    use crate::api::auth_middleware::permission_layer;
    use shared::model::permission::Permission;
    Router::new().nest(
        "/admin/music",
        admin_music_api_router()
            .layer(permission_layer!(app_state, Permission::PlaylistRead))
            .layer(axum::middleware::map_response(private_no_store)),
    )
}

/// Registers the `/music` routes inside the `/me` player router.
pub fn me_music_api_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/home", axum::routing::get(get_home))
        .route("/albums", axum::routing::get(get_albums))
        .route("/albums/{id}", axum::routing::get(get_album))
        .route("/artists", axum::routing::get(get_artists))
        .route("/artists/{id}", axum::routing::get(get_artist))
        .route("/songs", axum::routing::get(get_songs))
        .route("/genres", axum::routing::get(get_genres))
        .route("/genres/{name}", axum::routing::get(get_genre))
        .route("/playlists", axum::routing::get(get_playlists))
        .route("/playlists/{id}", axum::routing::get(get_playlist))
        .route("/search", axum::routing::get(get_search))
        .route("/lyrics/{track_id}", axum::routing::get(get_lyrics))
        .route("/radio", axum::routing::get(get_radio))
        .route("/tracks/{id}/stream-url", axum::routing::get(get_stream_url))
        .route("/star/{kind}/{id}", axum::routing::put(put_star).delete(delete_star))
        .route("/rating/{id}", axum::routing::put(put_rating))
        .route("/playlists", axum::routing::post(post_playlist))
        .route("/playlists/{id}", axum::routing::delete(delete_playlist))
        .route("/playlists/{id}/ops", axum::routing::post(post_playlist_ops))
        .route("/import/spotify", axum::routing::post(post_spotify_import))
        .route("/queue", axum::routing::get(get_queue))
        .route("/queue/position", axum::routing::put(put_queue_position))
        .route("/queue/ops", axum::routing::post(post_queue_ops))
        .route("/now-playing/{id}", axum::routing::post(post_now_playing))
        .route("/playback/refresh", axum::routing::post(post_playback_refresh))
        .route("/scrobble/{id}", axum::routing::post(post_scrobble))
        .layer(axum::middleware::map_response(private_no_store))
}

#[cfg(test)]
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
mod tests {
    use super::*;
    use crate::{
        api::{
            endpoints::music::subsonic::lyrics::store_test_entries,
            model::{create_test_app_state, PlayStat, TargetMusicSet},
        },
        auth::{create_cover_access_token, create_jwt_api_user},
        model::{
            ApiProxyConfig, Config, ConfigInput, ConfigSource, ConfigTarget, LibraryConfig, LibraryMetadataConfig,
            LibraryPlaylistConfig, LibraryScanDirectory, SourcesConfig,
        },
    };
    use axum::{
        body::{to_bytes, Body},
        http::{HeaderMap, Request, StatusCode},
    };
    use shared::model::{
        ApiProxyConfigDto, InputType, LibraryContentType, MusicQueuePageDto, Permission, PlayerCapabilitiesDto,
        PlayerFeaturesDto, ProxyUserCredentialsDto, TargetUserDto, UserId, WebAuthConfigDto, WebUiConfigDto,
        XtreamTargetOutputDto,
    };
    use std::{net::SocketAddr, sync::Arc};
    use tempfile::TempDir;
    use tower::ServiceExt;
    use tuliprox_library::library::{
        music_index::{MusicIndex, MusicScanDir},
        MediaMetadata, MetadataCacheEntry, MusicMetadata,
    };

    const DAY: i64 = 24 * 60 * 60 * 1000;

    fn test_track(title: &str, artist: &str, album: &str) -> MusicMetadata {
        MusicMetadata {
            title: title.to_string(),
            artist: artist.to_string(),
            album_artist: Some(artist.to_string()),
            album: album.to_string(),
            suffix: "mp3".to_string(),
            content_type: "audio/mpeg".to_string(),
            ..MusicMetadata::default()
        }
    }

    fn entry(path: &str, metadata: MusicMetadata) -> MetadataCacheEntry {
        MetadataCacheEntry::new(path.to_string(), 1, 1, MediaMetadata::Music(metadata))
    }

    #[test]
    fn decode_path_segment_rejects_a_plus_sign_in_an_escape() {
        assert_eq!(decode_path_segment("%+1"), "%+1");
        assert_eq!(decode_path_segment("%41"), "A");
        assert_eq!(decode_path_segment("a+b"), "a+b");
    }

    /// Six tracks: Abbey (Alpha Artist, Jazz, 1969, created 100),
    /// Zoo (Beta Band, Rock, 1975, created 400), Middle (Solo,
    /// Pop, 2000, created 300) and one other-target track.
    fn build_test_index(lib: &std::path::Path) -> (MusicIndex, Vec<MetadataCacheEntry>) {
        let base = lib.to_string_lossy().into_owned();
        let mut abbey_one = test_track("Abbey One", "Alpha Artist", "Abbey");
        abbey_one.year = Some(1969);
        abbey_one.genre = Some("Jazz".to_string());
        abbey_one.track = Some(1);
        abbey_one.duration_secs = Some(100);
        abbey_one.created = 1_700_000_100;
        abbey_one.cover_path = Some(format!("{base}/Alpha Artist/Abbey/cover.jpg"));
        abbey_one.lyrics = Some("embedded one\nembedded two".to_string());
        abbey_one.lyrics_path = Some(format!("{base}/Alpha Artist/Abbey/01 - Abbey One.lrc"));
        let mut abbey_two = test_track("Abbey Two", "Alpha Artist", "Abbey");
        abbey_two.year = Some(1969);
        abbey_two.genre = Some("Jazz".to_string());
        abbey_two.track = Some(2);
        abbey_two.duration_secs = Some(110);
        abbey_two.created = 1_700_000_100;
        abbey_two.lyrics = Some("plain two".to_string());
        let mut alpha = test_track("Alpha Song", "Beta Band", "Zoo");
        alpha.year = Some(1975);
        alpha.genre = Some("Rock".to_string());
        alpha.track = Some(1);
        alpha.duration_secs = Some(120);
        alpha.created = 1_700_000_400;
        let mut zulu = test_track("Zulu Song", "Beta Band", "Zoo");
        zulu.year = Some(1975);
        zulu.genre = Some("Rock".to_string());
        zulu.track = Some(2);
        zulu.duration_secs = Some(130);
        zulu.created = 1_700_000_400;
        let mut middle = test_track("Middle Song", "Solo", "Middle");
        middle.year = Some(2000);
        middle.genre = Some("Pop".to_string());
        middle.track = Some(1);
        middle.duration_secs = Some(90);
        middle.created = 1_700_000_300;
        let mut other = test_track("Other Song", "Other Artist", "Other Album");
        other.year = Some(2020);
        other.genre = Some("Blues".to_string());
        other.track = Some(1);
        other.duration_secs = Some(80);
        other.created = 1_700_000_500;
        let entries = vec![
            entry(&format!("{base}/Alpha Artist/Abbey/01 - Abbey One.mp3"), abbey_one),
            entry(&format!("{base}/Alpha Artist/Abbey/02 - Abbey Two.mp3"), abbey_two),
            entry(&format!("{base}/Beta Band/Zoo/01 - Alpha Song.mp3"), alpha),
            entry(&format!("{base}/Beta Band/Zoo/02 - Zulu Song.mp3"), zulu),
            entry(&format!("{base}/Solo/Middle/01 - Middle Song.mp3"), middle),
            entry(&format!("{base}/Other Artist/Other Album/01 - Other Song.mp3"), other),
        ];
        let index = MusicIndex::build(
            &entries,
            &[MusicScanDir {
                path: base,
                name: String::new(),
                content_type: LibraryContentType::Music,
                recursive: true,
                name_pattern: String::new(),
            }],
            "The",
        );
        (index, entries)
    }

    struct Ids {
        abbey_one: String,
        abbey_two: String,
        alpha: String,
        zulu: String,
        middle: String,
        other: String,
        abbey_album: String,
        zoo_album: String,
        middle_album: String,
        other_album: String,
        alpha_artist: String,
        beta_artist: String,
        other_artist: String,
    }

    fn ids_of(index: &MusicIndex) -> Ids {
        let track = |title: &str| {
            index.tracks().iter().find(|track| track.title.as_ref() == title).expect("fixture track").id.to_string()
        };
        let album = |name: &str| {
            index.albums().iter().find(|album| album.name.as_ref() == name).expect("fixture album").id.to_string()
        };
        let artist = |name: &str| {
            index.artists().iter().find(|artist| artist.name.as_ref() == name).expect("fixture artist").id.to_string()
        };
        Ids {
            abbey_one: track("Abbey One"),
            abbey_two: track("Abbey Two"),
            alpha: track("Alpha Song"),
            zulu: track("Zulu Song"),
            middle: track("Middle Song"),
            other: track("Other Song"),
            abbey_album: album("Abbey"),
            zoo_album: album("Zoo"),
            middle_album: album("Middle"),
            other_album: album("Other Album"),
            alpha_artist: artist("Alpha Artist"),
            beta_artist: artist("Beta Band"),
            other_artist: artist("Other Artist"),
        }
    }

    fn music_user(username: &str, music: bool, music_id: Option<&str>) -> ProxyUserCredentialsDto {
        ProxyUserCredentialsDto {
            username: username.to_string(),
            password: "pass".to_string(),
            ui_enabled: true,
            music_id: music_id.map(str::to_string),
            player_features: Some(PlayerFeaturesDto { music: Some(music), ..Default::default() }),
            ..Default::default()
        }
    }

    fn make_target(id: u16, name: &str) -> Arc<ConfigTarget> {
        Arc::new(ConfigTarget {
            managed_channels: Vec::new(),
            curation: None,
            id,
            enabled: true,
            name: name.to_string(),
            options: None,
            sort: None,
            filter: tuliprox_core::model::StagedFilter::default(),
            output: vec![
                tuliprox_core::model::TargetOutput::Xtream(tuliprox_core::model::XtreamTargetOutput::from(
                    &XtreamTargetOutputDto::default(),
                )),
                tuliprox_core::model::TargetOutput::M3u(tuliprox_core::model::M3uTargetOutput::from(
                    &shared::model::M3uTargetOutputDto::default(),
                )),
                tuliprox_core::model::TargetOutput::Subsonic(tuliprox_core::model::SubsonicTargetOutput::default()),
            ],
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

    fn make_music_only_target(id: u16, name: &str) -> Arc<ConfigTarget> {
        let mut target = make_target(id, name);
        Arc::make_mut(&mut target).output =
            vec![tuliprox_core::model::TargetOutput::Subsonic(tuliprox_core::model::SubsonicTargetOutput::default())];
        target
    }

    fn make_plain_target(id: u16, name: &str) -> Arc<ConfigTarget> {
        let mut target = make_target(id, name);
        Arc::make_mut(&mut target).output = vec![tuliprox_core::model::TargetOutput::M3u(
            tuliprox_core::model::M3uTargetOutput::from(&shared::model::M3uTargetOutputDto::default()),
        )];
        target
    }

    fn write_catalog(state: &AppState, target: &str, ids: &[String]) {
        let config = state.app_config.config.load();
        let target_path = tuliprox_repository::get_target_storage_path(&config, target).expect("target path");
        std::fs::create_dir_all(&target_path).expect("target dir");
        let file = serde_json::json!({ "version": 1, "track_ids": ids });
        std::fs::write(
            tuliprox_repository::get_target_music_tracks_file_path(&target_path),
            serde_json::to_string_pretty(&file).expect("catalog json"),
        )
        .expect("catalog write");
    }

    struct Env {
        _dir: TempDir,
        _lib: TempDir,
        state: Arc<AppState>,
        index: Arc<MusicIndex>,
        ids: Ids,
        alice: String,
        mallory: String,
        carol: String,
        eve: String,
        nora: String,
    }

    fn router(state: &Arc<AppState>) -> axum::Router {
        crate::api::endpoints::me_player_api::me_player_api_register("")
            .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
            .with_state(Arc::clone(state))
    }

    async fn get(state: &Arc<AppState>, token: &str, uri: &str) -> (StatusCode, serde_json::Value) {
        let request = Request::builder()
            .method("GET")
            .uri(uri)
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .expect("request builds");
        let response = router(state).oneshot(request).await.expect("router answers");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 10_000_000).await.expect("body reads");
        let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, value)
    }

    async fn get_raw(
        state: &Arc<AppState>,
        token: &str,
        uri: &str,
        accept: Option<&str>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut builder = Request::builder().method("GET").uri(uri).header("Authorization", format!("Bearer {token}"));
        if let Some(accept) = accept {
            builder = builder.header("Accept", accept);
        }
        let request = builder.body(Body::empty()).expect("request builds");
        let response = router(state).oneshot(request).await.expect("router answers");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), 10_000_000).await.expect("body reads");
        (status, headers, bytes.to_vec())
    }

    async fn call_jwt(
        state: &Arc<AppState>,
        token: &str,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        let mut builder = Request::builder().method(method).uri(uri).header("Authorization", format!("Bearer {token}"));
        if body.is_some() {
            builder = builder.header("Content-Type", "application/json");
        }
        let request =
            builder.body(body.map_or_else(Body::empty, |value| Body::from(value.to_string()))).expect("request builds");
        let response = router(state).oneshot(request).await.expect("router answers");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 10_000_000).await.expect("body reads");
        let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, value)
    }

    fn media_router(state: &Arc<AppState>) -> axum::Router {
        axum::Router::new()
            .merge(crate::api::endpoints::me_player_api::me_player_api_register(""))
            .nest("/api/v1", music_media_api_register(axum::Router::new()))
            .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
            .with_state(Arc::clone(state))
    }

    async fn call_media(
        state: &Arc<AppState>,
        uri: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut builder = Request::builder().method("GET").uri(uri);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let request = builder.body(Body::empty()).expect("request builds");
        let response = media_router(state).oneshot(request).await.expect("router answers");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), 10_000_000).await.expect("body reads").to_vec();
        (status, headers, bytes)
    }

    const MEDIA_SONG_BYTES: &[u8] = b"0123456789ABCDEFGHIJ";

    #[allow(clippy::used_underscore_binding)]
    fn abbey_dir(env: &Env) -> std::path::PathBuf { env._lib.path().join("Alpha Artist").join("Abbey") }

    fn write_media_files(env: &Env) {
        let dir = abbey_dir(env);
        std::fs::create_dir_all(&dir).expect("album dir");
        std::fs::write(dir.join("01 - Abbey One.mp3"), MEDIA_SONG_BYTES).expect("song writes");
        std::fs::write(dir.join("02 - Abbey Two.mp3"), b"second-song-bytes").expect("song writes");
    }

    fn write_cover_file(env: &Env) {
        let dir = abbey_dir(env);
        std::fs::create_dir_all(&dir).expect("album dir");
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0];
        bytes.extend_from_slice(b"fake-jpeg-cover-payload-for-the-media-tests");
        std::fs::write(dir.join("cover.jpg"), bytes).expect("cover writes");
    }

    fn ffmpeg_available() -> bool {
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
        headers.get(name).and_then(|value| value.to_str().ok()).map(str::to_string)
    }

    fn stream_token(env: &Env, subject: &str, resource: &str) -> String {
        create_bound_access_token(
            &env.state.app_config.access_token_secret,
            3600,
            scope::MUSIC_STREAM,
            subject,
            resource,
        )
    }

    fn subject_handle(key: &str) -> String { tuliprox_core::model::music_state_subject_handle(key) }

    fn item_ids(page: &serde_json::Value) -> Vec<String> {
        page["items"]
            .as_array()
            .expect("items array")
            .iter()
            .map(|item| item["id"].as_str().expect("id").to_string())
            .collect()
    }

    fn titles(items: &[serde_json::Value]) -> Vec<String> {
        items.iter().map(|item| item["title"].as_str().expect("title").to_string()).collect()
    }

    async fn setup_env() -> Env {
        let dir = TempDir::new().expect("storage temp dir");
        let lib = TempDir::new().expect("lib temp dir");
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
        let lib_path = lib.path().to_string_lossy().into_owned();
        let mut config = Config {
            storage_dir: dir.path().to_string_lossy().into_owned(),
            web_ui: Some((&web_ui_dto).into()),
            library: Some(LibraryConfig {
                enabled: true,
                scan_directories: vec![LibraryScanDirectory {
                    enabled: true,
                    path: lib_path.clone(),
                    content_type: LibraryContentType::Music,
                    ..Default::default()
                }],
                supported_vod_extensions: Vec::new(),
                supported_audio_extensions: Vec::new(),
                metadata: LibraryMetadataConfig {
                    read_existing: tuliprox_core::model::LibraryMetadataReadConfig {
                        kodi: false,
                        jellyfin: false,
                        plex: false,
                    },
                    fallback_to_filename: false,
                    formats: Vec::new(),
                },
                playlist: LibraryPlaylistConfig {
                    movie_category: Arc::from(""),
                    series_category: Arc::from(""),
                    music_category: Arc::from(""),
                },
                thumbnails: tuliprox_core::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
                max_radio_transcodes: 4,
                max_channel_transcodes: 2,
            }),
            ..Default::default()
        };
        config.backup_dir = Some(dir.path().join("backup").to_string_lossy().into_owned());
        let state = create_test_app_state(config);
        // The admin-reader JWT below names a configured web user,
        // like a real deployment: admin media tokens redeem only
        // while that account keeps its permission.
        {
            let mut loaded = (*state.app_config.config.load_full()).clone();
            if let Some(auth) = loaded.web_ui.as_mut().and_then(|ui| ui.auth.as_mut()) {
                auth.t_users = Some(vec![crate::model::WebUiUser {
                    username: "admin-reader".to_string(),
                    password_hash: "reader-secret".to_string(),
                    groups: vec!["admin".to_string()],
                }]);
            }
            state.app_config.config.store(Arc::new(loaded));
        }
        state.app_config.sources.store(Arc::new(SourcesConfig {
            inputs: vec![
                Arc::new(ConfigInput {
                    name: Arc::from("musicin"),
                    input_type: InputType::MusicLibrary,
                    ..ConfigInput::default()
                }),
                Arc::new(ConfigInput {
                    name: Arc::from("test-radio"),
                    input_type: InputType::MusicRadio,
                    enabled: true,
                    radio: Some(tuliprox_core::model::RadioInputConfig {
                        stations: vec![
                            tuliprox_core::model::RadioStation { name: Arc::from("Jazz"), ..Default::default() },
                            tuliprox_core::model::RadioStation { name: Arc::from("Blues"), ..Default::default() },
                        ],
                    }),
                    ..ConfigInput::default()
                }),
            ],
            sources: vec![ConfigSource {
                inputs: vec![Arc::from("musicin"), Arc::from("test-radio")],
                targets: vec![
                    make_target(1, "main"),
                    make_target(2, "other"),
                    make_target(3, "empty"),
                    make_music_only_target(4, "musiconly"),
                    make_plain_target(5, "plain"),
                ],
            }],
            ..Default::default()
        }));
        let dto = ApiProxyConfigDto {
            user: vec![
                TargetUserDto {
                    target: "main".to_string(),
                    credentials: vec![
                        music_user("alice", true, Some("alice-id")),
                        music_user("carol", false, Some("carol-id")),
                        music_user("eve", true, None),
                    ],
                },
                TargetUserDto {
                    target: "other".to_string(),
                    credentials: vec![music_user("mallory", true, Some("mallory-id"))],
                },
                TargetUserDto {
                    target: "empty".to_string(),
                    credentials: vec![music_user("nora", true, Some("nora-id"))],
                },
            ],
            ..Default::default()
        };
        let mut api_proxy = ApiProxyConfig::from(&dto);
        for target_user in &mut api_proxy.user {
            for credentials in &mut target_user.credentials {
                Arc::make_mut(credentials).resolve_plan(&std::collections::HashMap::new());
            }
        }
        state.app_config.set_api_proxy(api_proxy).expect("api proxy stays valid");
        state.subsonic_users.seed_accounts_for_test(&[
            ("alice", Some("alice-id")),
            ("carol", Some("carol-id")),
            ("mallory", Some("mallory-id")),
            ("nora", Some("nora-id")),
        ]);

        let (index, entries) = build_test_index(lib.path());
        store_test_entries(&state, &entries);
        let ids = ids_of(&index);
        let generation = state.music_index.begin_rebuild();
        assert!(state.music_index.publish(generation, index.clone()), "index publishes");
        write_catalog(
            &state,
            "main",
            &[ids.abbey_one.clone(), ids.abbey_two.clone(), ids.alpha.clone(), ids.zulu.clone(), ids.middle.clone()],
        );
        write_catalog(&state, "other", std::slice::from_ref(&ids.other));
        write_catalog(
            &state,
            "musiconly",
            &[ids.abbey_one.clone(), ids.abbey_two.clone(), ids.alpha.clone(), ids.zulu.clone(), ids.middle.clone()],
        );

        let lrc_dir = lib.path().join("Alpha Artist").join("Abbey");
        std::fs::create_dir_all(&lrc_dir).expect("album dir");
        std::fs::write(lrc_dir.join("01 - Abbey One.lrc"), "[offset:100]\n[00:01.00]first\n[00:02.00]second\n")
            .expect("lrc write");

        let now = now_ms();
        let seed_ids = (&ids.abbey_one, &ids.abbey_two, &ids.alpha, &ids.zulu, &ids.middle, &ids.other);
        let (abbey_one, abbey_two, alpha, zulu, middle, other) = (
            seed_ids.0.clone(),
            seed_ids.1.clone(),
            seed_ids.2.clone(),
            seed_ids.3.clone(),
            seed_ids.4.clone(),
            seed_ids.5.clone(),
        );
        let (abbey_one_kept, other_kept) = (abbey_one.clone(), other.clone());
        state
            .subsonic_users
            .update("music:alice-id", move |data| {
                data.set_play(abbey_one.clone(), PlayStat { count: 5, last_ms: now - 70 * DAY });
                data.set_play(alpha.clone(), PlayStat { count: 4, last_ms: now - 61 * DAY });
                data.set_play(zulu.clone(), PlayStat { count: 2, last_ms: now - DAY });
                data.set_play(middle.clone(), PlayStat { count: 4, last_ms: now - 10 * DAY });
                data.set_starred(abbey_one.clone(), now - 90 * DAY);
                data.set_starred(abbey_two.clone(), now - 90 * DAY);
                data.set_starred(middle.clone(), now - 90 * DAY);
                data.set_rating(zulu.clone(), 5);
                for _ in 0..3 {
                    data.record_recent_play(&abbey_one, now - 28 * DAY);
                }
                data.record_recent_play(&alpha, now - 14 * DAY);
                data.record_recent_play(&middle, now - 10 * DAY);
                data.record_recent_play(&other, now - DAY);
                for _ in 0..2 {
                    data.record_recent_play(&zulu, now - 60_000);
                }
                data.record_recent_play(&abbey_two, now - 30_000);
                data.upsert_playlist(PlaylistData {
                    id: "pl-mine".to_string(),
                    name: "Mine".to_string(),
                    comment: None,
                    public: false,
                    created_ms: 1_000,
                    changed_ms: 2_000,
                    entries: vec![abbey_one.clone(), other.clone(), zulu.clone()],
                    source_url: None,
                    order: 0,
                    revision: 0,
                });
                data.upsert_playlist(PlaylistData {
                    id: "pl-alice-public".to_string(),
                    name: "Alice Public".to_string(),
                    comment: Some("shared".to_string()),
                    public: true,
                    created_ms: 3_000,
                    changed_ms: 4_000,
                    entries: vec![alpha.clone()],
                    source_url: None,
                    order: 1,
                    revision: 0,
                });
                data.next_playlist_order = 2;
                Ok(())
            })
            .await
            .expect("alice state seeds");
        state
            .subsonic_users
            .update("music:mallory-id", move |data| {
                data.upsert_playlist(PlaylistData {
                    id: "pl-public".to_string(),
                    name: "Mallory Public".to_string(),
                    comment: None,
                    public: true,
                    created_ms: 5_000,
                    changed_ms: 6_000,
                    entries: vec![other_kept.clone(), abbey_one_kept],
                    source_url: None,
                    order: 0,
                    revision: 0,
                });
                data.upsert_playlist(PlaylistData {
                    id: "pl-private".to_string(),
                    name: "Mallory Private".to_string(),
                    comment: None,
                    public: false,
                    created_ms: 7_000,
                    changed_ms: 8_000,
                    entries: vec![other_kept],
                    source_url: None,
                    order: 1,
                    revision: 0,
                });
                data.next_playlist_order = 2;
                Ok(())
            })
            .await
            .expect("mallory state seeds");

        let web_auth =
            state.app_config.config.load().web_ui.as_ref().expect("web ui").auth.as_ref().expect("web auth").clone();
        let token = |username: &str| create_jwt_api_user(&web_auth, username, UserId::api(username)).expect("jwt");
        Env {
            _dir: dir,
            _lib: lib,
            state,
            index: Arc::new(index),
            ids,
            alice: token("alice"),
            mallory: token("mallory"),
            carol: token("carol"),
            eve: token("eve"),
            nora: token("nora"),
        }
    }

    #[tokio::test]
    async fn capabilities_music_flag_follows_feature_id_and_catalog() {
        let env = setup_env().await;
        let flag = |value: &serde_json::Value| value["music"].as_bool().expect("music flag");
        let (status, alice) = get(&env.state, &env.alice, "/api/v1/me/capabilities").await;
        assert_eq!(status, StatusCode::OK);
        assert!(flag(&alice));
        let dto: PlayerCapabilitiesDto = serde_json::from_value(alice).expect("capabilities dto");
        assert!(dto.music);
        let (_, mallory) = get(&env.state, &env.mallory, "/api/v1/me/capabilities").await;
        assert!(flag(&mallory), "other target has its own catalog: {mallory}");
        let (_, carol) = get(&env.state, &env.carol, "/api/v1/me/capabilities").await;
        assert!(!flag(&carol), "music feature off: {carol}");
        let (_, eve) = get(&env.state, &env.eve, "/api/v1/me/capabilities").await;
        assert!(!flag(&eve), "no music id: {eve}");
        let (_, nora) = get(&env.state, &env.nora, "/api/v1/me/capabilities").await;
        assert!(!flag(&nora), "empty target catalog: {nora}");
        for (token, label) in [(&env.carol, "carol"), (&env.eve, "eve"), (&env.nora, "nora")] {
            let (status, body) = get(&env.state, token, "/api/v1/me/music/albums").await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{label}: {body}");
            assert_eq!(body, serde_json::json!({ "error": "music_not_available" }), "{label}");
        }
    }

    fn remove_subsonic_outputs(state: &AppState) {
        let mut sources = state.app_config.sources.load_full();
        for source in &mut Arc::make_mut(&mut sources).sources {
            for target in &mut source.targets {
                Arc::make_mut(target)
                    .output
                    .retain(|output| !matches!(output, tuliprox_core::model::TargetOutput::Subsonic(_)));
            }
        }
        state.app_config.sources.store(sources);
    }

    #[tokio::test]
    async fn music_and_radio_hide_without_the_subsonic_output() {
        let env = setup_env().await;
        persist_radio_station(&env.state, "main", "Jazz").await;
        let jazz_id = shared::model::radio_station_id("test-radio", "Jazz");
        let flag = |value: &serde_json::Value| value["music"].as_bool().expect("music flag");

        let (status, caps) = get(&env.state, &env.alice, "/api/v1/me/capabilities").await;
        assert_eq!(status, StatusCode::OK);
        assert!(flag(&caps), "{caps}");
        let (status, albums) = get(&env.state, &env.alice, "/api/v1/me/music/albums").await;
        assert_eq!(status, StatusCode::OK, "{albums}");
        assert_eq!(
            item_ids(&albums),
            vec![env.ids.abbey_album.clone(), env.ids.middle_album.clone(), env.ids.zoo_album.clone()]
        );
        let (status, radio) = get(&env.state, &env.alice, "/api/v1/me/music/radio").await;
        assert_eq!(status, StatusCode::OK, "{radio}");
        let stations = radio.as_array().expect("station array");
        assert_eq!(stations.len(), 1, "{radio}");
        assert_eq!(stations[0]["id"], jazz_id);
        assert_eq!(stations[0]["name"], "Jazz");

        remove_subsonic_outputs(&env.state);

        let (_, caps) = get(&env.state, &env.alice, "/api/v1/me/capabilities").await;
        assert!(!flag(&caps), "no subsonic output, no music capability: {caps}");
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/albums").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "music_not_available" }));
        let (status, radio) = get(&env.state, &env.alice, "/api/v1/me/music/radio").await;
        assert_eq!(status, StatusCode::OK, "{radio}");
        assert_eq!(radio, serde_json::json!([]), "the radio list follows the same gate");
    }

    #[tokio::test]
    async fn album_lists_are_exact_per_sort_and_target() {
        let env = setup_env().await;
        let ids = &env.ids;
        let cases: Vec<(&str, Vec<String>)> = vec![
            ("name", vec![ids.abbey_album.clone(), ids.middle_album.clone(), ids.zoo_album.clone()]),
            ("artist", vec![ids.abbey_album.clone(), ids.zoo_album.clone(), ids.middle_album.clone()]),
            ("year", vec![ids.abbey_album.clone(), ids.zoo_album.clone(), ids.middle_album.clone()]),
            ("frequent", vec![ids.zoo_album.clone(), ids.abbey_album.clone(), ids.middle_album.clone()]),
            ("recent", vec![ids.zoo_album.clone(), ids.middle_album.clone(), ids.abbey_album.clone()]),
        ];
        for (sort, expected) in cases {
            let (status, body) = get(&env.state, &env.alice, &format!("/api/v1/me/music/albums?sort={sort}")).await;
            assert_eq!(status, StatusCode::OK, "{sort}: {body}");
            assert_eq!(body["total"], 3, "{sort}");
            assert_eq!(item_ids(&body), expected, "{sort}");
        }
        // Default sort is name.
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/albums").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(item_ids(&body), vec![ids.abbey_album.clone(), ids.middle_album.clone(), ids.zoo_album.clone()]);
        assert_eq!(body["items"][0]["name"], "Abbey");
        assert_eq!(body["items"][0]["genre"], "Jazz");
        assert_eq!(body["items"][0]["year"], 1969);
        assert_eq!(body["items"][0]["song_count"], 2);
        // Random order differs per call; the full page is the exact set.
        let (status, first) = get(&env.state, &env.alice, "/api/v1/me/music/albums?sort=random&limit=50").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(first["total"], 3);
        let mut random_ids = item_ids(&first);
        random_ids.sort();
        let mut expected_ids = vec![ids.abbey_album.clone(), ids.middle_album.clone(), ids.zoo_album.clone()];
        expected_ids.sort();
        assert_eq!(random_ids, expected_ids);
        // Mallory only sees the other target album.
        let (status, body) = get(&env.state, &env.mallory, "/api/v1/me/music/albums").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(item_ids(&body), vec![ids.other_album.clone()]);
        assert_eq!(body["total"], 1);
    }

    #[tokio::test]
    async fn album_random_seed_pages_are_stable_and_complete() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (status, full) = get(&env.state, &env.alice, "/api/v1/me/music/albums?sort=random&seed=42&limit=50").await;
        assert_eq!(status, StatusCode::OK, "{full}");
        assert_eq!(full["seed"], 42);
        let full_ids = item_ids(&full);
        assert_eq!(full_ids.len(), 3);

        let (status, page_one) =
            get(&env.state, &env.alice, "/api/v1/me/music/albums?sort=random&seed=42&offset=0&limit=2").await;
        assert_eq!(status, StatusCode::OK, "{page_one}");
        let (status, page_two) =
            get(&env.state, &env.alice, "/api/v1/me/music/albums?sort=random&seed=42&offset=2&limit=2").await;
        assert_eq!(status, StatusCode::OK, "{page_two}");
        let page_one_ids = item_ids(&page_one);
        let page_two_ids = item_ids(&page_two);
        assert_eq!(page_one_ids.len(), 2);
        assert_eq!(page_two_ids.len(), 1);
        let mut paged = page_one_ids.clone();
        paged.extend(page_two_ids.iter().cloned());
        assert_eq!(paged, full_ids, "seeded pages keep the single-page order");
        let mut union = paged.clone();
        union.sort();
        let mut expected = vec![ids.abbey_album.clone(), ids.middle_album.clone(), ids.zoo_album.clone()];
        expected.sort();
        assert_eq!(union, expected, "pages cover the full set without duplicates");

        // Without a seed the answer carries a fresh one for the next page.
        let (status, first) = get(&env.state, &env.alice, "/api/v1/me/music/albums?sort=random&offset=0&limit=2").await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let fresh_seed = first["seed"].as_u64().expect("fresh seed in the response");
        let (status, second) = get(
            &env.state,
            &env.alice,
            &format!("/api/v1/me/music/albums?sort=random&seed={fresh_seed}&offset=2&limit=2"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{second}");
        let mut continued = item_ids(&first);
        continued.extend(item_ids(&second));
        assert_eq!(continued.len(), 3);
        union.clone_from(&continued);
        union.sort();
        assert_eq!(union, expected, "the returned seed continues the same shuffle");

        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/albums?sort=random&seed=nope").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, serde_json::json!({ "error": "invalid_seed" }));
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/albums?sort=name").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.get("seed").is_none(), "non-random pages carry no seed: {body}");
    }

    #[tokio::test]
    async fn song_and_artist_lists_are_exact() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?sort=title").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 5);
        assert_eq!(
            item_ids(&body),
            vec![ids.abbey_one.clone(), ids.abbey_two.clone(), ids.alpha.clone(), ids.middle.clone(), ids.zulu.clone()]
        );
        assert_eq!(body["items"][0]["artist"], "Alpha Artist");
        assert_eq!(body["items"][0]["album"], "Abbey");
        assert_eq!(body["items"][0]["album_id"], ids.abbey_album);
        assert_eq!(body["items"][0]["cover_id"], ids.abbey_album, "cover follows the album");
        assert_eq!(body["items"][0]["duration_secs"], 100);
        assert_eq!(body["items"][0]["track_no"], 1);
        assert_eq!(body["items"][0]["play_count"], 5);
        assert_eq!(body["items"][0]["starred"], true);
        assert_eq!(body["items"][4]["rating"], 5, "zulu rating");
        assert_eq!(body["items"][4]["play_count"], 2);
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?sort=artist").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            item_ids(&body),
            vec![ids.abbey_one.clone(), ids.abbey_two.clone(), ids.alpha.clone(), ids.zulu.clone(), ids.middle.clone()]
        );
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?sort=recent").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            item_ids(&body),
            vec![ids.zulu.clone(), ids.middle.clone(), ids.alpha.clone(), ids.abbey_one.clone(), ids.abbey_two.clone()]
        );
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/artists").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 3);
        assert_eq!(
            item_ids(&body),
            vec![
                ids.alpha_artist.clone(),
                ids.beta_artist.clone(),
                env.index.artists().iter().find(|a| a.name.as_ref() == "Solo").expect("solo").id.to_string()
            ]
        );
    }

    #[tokio::test]
    async fn songs_recent_pages_cross_the_played_boundary_exactly() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?sort=recent&offset=3&limit=2").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 5);
        assert_eq!(item_ids(&body), vec![ids.abbey_one.clone(), ids.abbey_two.clone()]);
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?sort=recent&offset=4&limit=2").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(item_ids(&body), vec![ids.abbey_two.clone()]);
        let (status, body) =
            get(&env.state, &env.alice, &format!("/api/v1/me/music/artists/{}?offset=1&limit=1", ids.beta_artist))
                .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(titles(body["top_tracks"].as_array().expect("top tracks")), vec!["Zulu Song"]);
        let (status, body) =
            get(&env.state, &env.alice, &format!("/api/v1/me/music/artists/{}?offset=0&limit=1", ids.beta_artist))
                .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(titles(body["top_tracks"].as_array().expect("top tracks")), vec!["Alpha Song"]);
    }

    #[tokio::test]
    async fn paging_boundaries_and_bad_params_are_exact() {
        let env = setup_env().await;
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?sort=title&offset=0&limit=2").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 5);
        assert_eq!(item_ids(&body), vec![env.ids.abbey_one.clone(), env.ids.abbey_two.clone()]);
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?sort=title&offset=5&limit=2").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 5);
        assert_eq!(body["items"], serde_json::json!([]), "offset == total is an empty page");
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?limit=0").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, serde_json::json!({ "error": "invalid_limit" }));
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?limit=9999").await;
        assert_eq!(status, StatusCode::OK, "limit above the cap clamps: {body}");
        assert_eq!(body["total"], 5);
        assert_eq!(body["items"].as_array().expect("items").len(), 5);
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?offset=-1").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, serde_json::json!({ "error": "invalid_offset" }));
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?limit=abc").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, serde_json::json!({ "error": "invalid_limit" }));
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/albums?sort=bogus").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, serde_json::json!({ "error": "invalid_sort" }));
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/search").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, serde_json::json!({ "error": "missing_query" }));
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/search?q=").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, serde_json::json!({ "error": "missing_query" }));
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/search?q=%20").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, serde_json::json!({ "error": "missing_query" }));
    }

    #[tokio::test]
    async fn detail_routes_return_exact_bodies_and_cross_target_404() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (status, body) = get(&env.state, &env.alice, &format!("/api/v1/me/music/albums/{}", ids.abbey_album)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["album"]["id"], ids.abbey_album);
        assert_eq!(body["album"]["cover_id"], ids.abbey_album);
        assert_eq!(body["album"]["song_count"], 2);
        assert_eq!(body["album"]["duration_secs"], 210);
        assert_eq!(body["album"]["created_ms"], 1_700_000_100_000_i64);
        assert_eq!(titles(body["tracks"].as_array().expect("tracks")), vec!["Abbey One", "Abbey Two"]);
        assert_eq!(body["tracks"][0]["suffix"], "mp3");
        assert_eq!(body["tracks"][0]["content_type"], "audio/mpeg");

        let (status, body) =
            get(&env.state, &env.alice, &format!("/api/v1/me/music/artists/{}", ids.beta_artist)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["artist"]["id"], ids.beta_artist);
        assert_eq!(body["artist"]["album_count"], 1);
        assert_eq!(body["albums"].as_array().expect("albums").len(), 1);
        assert_eq!(body["albums"][0]["id"], ids.zoo_album);
        assert_eq!(titles(body["top_tracks"].as_array().expect("top tracks")), vec!["Alpha Song", "Zulu Song"]);

        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/genres/Rock").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["genre"], serde_json::json!({ "name": "Rock", "song_count": 2, "album_count": 1 }));
        assert_eq!(body["albums_total"], 1);
        assert_eq!(body["songs_total"], 2);
        assert_eq!(body["albums"][0]["id"], ids.zoo_album);
        assert_eq!(titles(body["songs"].as_array().expect("songs")), vec!["Alpha Song", "Zulu Song"]);
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/genres/rock").await;
        assert_eq!(status, StatusCode::OK, "genre name ignores case: {body}");
        assert_eq!(body["genre"]["name"], "Rock");

        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/genres").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 3);
        let names: Vec<&str> =
            body["items"].as_array().expect("items").iter().map(|item| item["name"].as_str().expect("name")).collect();
        assert_eq!(names, vec!["Jazz", "Pop", "Rock"]);

        // Every detail route answers 404 for ids of the other target
        // and for unknown ids alike.
        let cross: Vec<String> = vec![
            format!("/api/v1/me/music/albums/{}", ids.other_album),
            format!("/api/v1/me/music/artists/{}", ids.other_artist),
            format!("/api/v1/me/music/lyrics/{}", ids.other),
            "/api/v1/me/music/genres/Blues".to_string(),
            "/api/v1/me/music/albums/al-nope".to_string(),
            "/api/v1/me/music/artists/ar-nope".to_string(),
            "/api/v1/me/music/lyrics/tr-nope".to_string(),
            "/api/v1/me/music/genres/Nope".to_string(),
        ];
        for uri in cross {
            let (status, body) = get(&env.state, &env.alice, &uri).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
            assert_eq!(body, serde_json::json!({ "error": "not_found" }), "{uri}");
        }
        let (status, body) =
            get(&env.state, &env.mallory, &format!("/api/v1/me/music/albums/{}", ids.abbey_album)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "reverse direction: {body}");
    }

    #[tokio::test]
    async fn playlists_list_own_and_public_with_visible_counts() {
        let env = setup_env().await;
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 3);
        assert_eq!(item_ids(&body), vec!["pl-mine", "pl-alice-public", "pl-public"]);
        assert_eq!(body["items"][0]["owner"], "alice");
        assert_eq!(body["items"][0]["public"], false);
        assert_eq!(body["items"][0]["song_count"], 2, "invisible entry stays hidden");
        assert_eq!(body["items"][0]["duration_secs"], 100 + 130);
        assert_eq!(body["items"][2]["owner"], "mallory");
        assert_eq!(body["items"][2]["song_count"], 1, "only the visible entry counts");

        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists/pl-mine").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["name"], "Mine");
        assert_eq!(titles(body["items"].as_array().expect("tracks")), vec!["Abbey One", "Zulu Song"]);

        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists/pl-public").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["owner"], "mallory");
        assert_eq!(titles(body["items"].as_array().expect("tracks")), vec!["Abbey One"]);

        for uri in ["/api/v1/me/music/playlists/pl-private", "/api/v1/me/music/playlists/pl-nope"] {
            let (status, body) = get(&env.state, &env.alice, uri).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
            assert_eq!(body, serde_json::json!({ "error": "not_found" }));
        }
        let (status, _) = get(&env.state, &env.mallory, "/api/v1/me/music/playlists/pl-mine").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "private playlist of alice");
    }

    #[tokio::test]
    async fn playlists_page_items_carry_their_own_summaries_and_the_total() {
        let env = setup_env().await;
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists?limit=1&offset=0").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 3);
        assert_eq!(item_ids(&body), vec!["pl-mine"]);
        assert_eq!(body["items"][0]["owner"], "alice");
        assert_eq!(body["items"][0]["song_count"], 2);
        assert_eq!(body["items"][0]["duration_secs"], 100 + 130);

        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists?limit=1&offset=1").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 3);
        assert_eq!(item_ids(&body), vec!["pl-alice-public"]);
        assert_eq!(body["items"][0]["song_count"], 1);
        assert_eq!(body["items"][0]["duration_secs"], 120);

        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists?limit=1&offset=2").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 3);
        assert_eq!(item_ids(&body), vec!["pl-public"]);
        assert_eq!(body["items"][0]["owner"], "mallory");
        assert_eq!(body["items"][0]["song_count"], 1);
        assert_eq!(body["items"][0]["duration_secs"], 100);

        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists?own=true&limit=1&offset=1").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 2);
        assert_eq!(item_ids(&body), vec!["pl-alice-public"]);
        assert_eq!(body["items"][0]["song_count"], 1);
        assert_eq!(body["items"][0]["duration_secs"], 120);
    }

    #[test]
    fn queue_page_counts_visible_and_locates_current_without_collecting_all() {
        let mut tracks = Vec::new();
        for (index, title) in ["A", "B", "C", "D"].iter().enumerate() {
            let mut metadata = test_track(title, "Artist", "Album");
            metadata.duration_secs = Some(60);
            tracks.push(entry(&format!("/lib/Artist/Album/0{index} - {title}.mp3"), metadata));
        }
        let index = Arc::new(MusicIndex::build(
            &tracks,
            &[MusicScanDir {
                path: "/lib".to_string(),
                name: String::new(),
                content_type: LibraryContentType::Music,
                recursive: true,
                name_pattern: String::new(),
            }],
            "The",
        ));
        let track_id = |title: &str| {
            index.tracks().iter().find(|track| track.title.as_ref() == title).expect("fixture track").id.to_string()
        };
        // B stays hidden for this view.
        let view = MusicView::build(
            Arc::clone(&index),
            Arc::new(TargetMusicSet::new([track_id("A"), track_id("C"), track_id("D")])),
        );
        let queue_entry = |order: u64, entry_id: u64, title: &str| crate::api::model::QueueEntryData {
            order,
            entry_id,
            track_id: track_id(title),
        };
        let queue = QueueData {
            entries: vec![
                queue_entry(10, 100, "A"),
                queue_entry(20, 200, "B"),
                queue_entry(30, 300, "C"),
                queue_entry(40, 400, "D"),
            ],
            current_entry_id: Some(300),
            ..QueueData::default()
        };
        let (total, current, offset, page) = queue_page(&view, &queue, 0, 1, true);
        assert_eq!(total, 3);
        assert_eq!(current, Some(1));
        assert_eq!(offset, 1);
        assert_eq!(page, vec![(300, Arc::from(track_id("C").as_str()))]);
        let (total, current, offset, page) = queue_page(&view, &queue, 0, 2, true);
        assert_eq!((total, current, offset), (3, Some(1), 0));
        assert_eq!(page, vec![(100, Arc::from(track_id("A").as_str())), (300, Arc::from(track_id("C").as_str()))]);
        let (_, _, _, page) = queue_page(&view, &queue, 5, 2, false);
        assert_eq!(page, Vec::<(u64, Arc<str>)>::new());
        let hidden_current = QueueData { current_entry_id: Some(200), ..queue.clone() };
        let (total, current, _, _) = queue_page(&view, &hidden_current, 0, 2, false);
        assert_eq!((total, current), (3, None), "a hidden current entry has no index");
    }

    #[test]
    fn playlist_page_entry_drops_private_and_deleted_and_answers_the_current_record() {
        let mut song = test_track("Song", "Artist", "Album");
        song.duration_secs = Some(42);
        let index = Arc::new(MusicIndex::build(
            &[entry("/lib/Artist/Album/01 - Song.mp3", song)],
            &[MusicScanDir {
                path: "/lib".to_string(),
                name: String::new(),
                content_type: LibraryContentType::Music,
                recursive: true,
                name_pattern: String::new(),
            }],
            "The",
        ));
        // The build generates the track id from the path, so read
        // it from the index: the summary below must walk the one
        // visible entry instead of answering zero for a wrong id.
        let track_id = index.tracks()[0].id.to_string();
        assert!(track_id.starts_with("tr-") && track_id.len() > 3, "generated track id: {track_id}");
        let view = MusicView::build(Arc::clone(&index), Arc::new(TargetMusicSet::new([track_id.clone()])));
        let hidden_view = MusicView::build(Arc::clone(&index), Arc::new(TargetMusicSet::new(Vec::<String>::new())));
        let header = crate::api::model::PlaylistHeaderInfo {
            id: "pl-1".to_string(),
            name: "One".to_string(),
            comment: None,
            public: true,
            created_ms: 1,
            changed_ms: 2,
            source_url: None,
            revision: 3,
            entry_count: 1,
        };
        let data_with =
            |playlist: PlaylistData| UserStateData { playlists: vec![playlist], ..UserStateData::default() };
        let playlist = |public: bool, revision: u64| PlaylistData {
            id: "pl-1".to_string(),
            name: "One".to_string(),
            comment: None,
            public,
            created_ms: 1,
            changed_ms: 2,
            entries: vec![track_id.clone()],
            source_url: None,
            order: 0,
            revision,
        };
        let empty = |view: &MusicView, own: bool| playlist_page_entry(view, &UserStateData::default(), &header, own);
        assert_eq!(empty(&view, false), None, "a deleted playlist drops out for another owner");
        assert_eq!(empty(&view, true), None, "a deleted playlist drops out for its owner");
        let entry_of = |view: &MusicView, data: &UserStateData, own: bool| {
            playlist_page_entry(view, data, &header, own)
                .map(|(current, summary)| (current.id, current.revision, summary))
        };
        assert_eq!(
            entry_of(&view, &data_with(playlist(false, 3)), false),
            None,
            "a private playlist drops out for another owner"
        );
        assert_eq!(
            entry_of(&view, &data_with(playlist(false, 3)), true),
            Some(("pl-1".to_string(), 3, (1, 42, None))),
            "the owner keeps its private playlist, summarizing the visible entry"
        );
        assert_eq!(
            entry_of(&hidden_view, &data_with(playlist(false, 3)), true),
            Some(("pl-1".to_string(), 3, (0, 0, None))),
            "an invisible entry contributes no count or duration"
        );
        assert_eq!(
            entry_of(&view, &data_with(playlist(true, 4)), false),
            Some(("pl-1".to_string(), 4, (1, 42, None))),
            "a moved public playlist answers its current revision"
        );
    }

    #[test]
    fn playlist_page_derives_total_and_slice_from_eligible_headers() {
        let playlist = |id: &str, public: bool| PlaylistData {
            id: id.to_string(),
            name: id.to_string(),
            comment: None,
            public,
            created_ms: 1,
            changed_ms: 1,
            entries: Vec::new(),
            source_url: None,
            order: 0,
            revision: 1,
        };
        let data = UserStateData {
            playlists: vec![playlist("pl-1", true), playlist("pl-2", false), playlist("pl-3", true)],
            ..UserStateData::default()
        };
        let wanted: HashSet<String> =
            ["pl-1", "pl-2", "pl-3", "pl-4"].iter().map(std::string::ToString::to_string).collect();
        assert_eq!(
            eligible_playlist_ids(&data, &wanted, false),
            HashSet::from(["pl-1".to_string(), "pl-3".to_string()]),
            "another owner loses the private and the deleted playlist"
        );
        assert_eq!(
            eligible_playlist_ids(&data, &wanted, true),
            HashSet::from(["pl-1".to_string(), "pl-2".to_string(), "pl-3".to_string()]),
            "the owner keeps its private playlist"
        );
        let header = |id: &str| {
            (
                "alice".to_string(),
                crate::api::model::PlaylistHeaderInfo {
                    id: id.to_string(),
                    name: id.to_string(),
                    comment: None,
                    public: true,
                    created_ms: 1,
                    changed_ms: 1,
                    source_url: None,
                    revision: 1,
                    entry_count: 0,
                },
            )
        };
        let ids_of =
            |page: Vec<PlaylistListingEntry>| page.into_iter().map(|(_, listed)| listed.id).collect::<Vec<_>>();
        let eligible = [true, false, true, false];
        let (total, page) = playlist_page_from_eligible(
            vec![header("pl-1"), header("pl-2"), header("pl-3"), header("pl-4")],
            &eligible,
            0,
            1,
        );
        assert_eq!(total, 2);
        assert_eq!(ids_of(page), vec!["pl-1".to_string()]);
        let (total, page) = playlist_page_from_eligible(
            vec![header("pl-1"), header("pl-2"), header("pl-3"), header("pl-4")],
            &eligible,
            1,
            1,
        );
        assert_eq!(total, 2);
        assert_eq!(ids_of(page), vec!["pl-3".to_string()], "the second page holds the next eligible playlist");
        let (total, page) = playlist_page_from_eligible(
            vec![header("pl-1"), header("pl-2"), header("pl-3"), header("pl-4")],
            &eligible,
            2,
            1,
        );
        assert_eq!((total, ids_of(page)), (2, Vec::<String>::new()));
    }

    #[test]
    fn cover_urls_mint_once_per_cover_per_request() {
        let ctx = CoverCtx {
            secret: [7; 32],
            subject: "music:alice-id".to_string(),
            subject_handle: "0".repeat(32),
            issuer_param: None,
            cover_scope: scope::MUSIC_COVER,
            media_base: "/api/v1/music".to_string(),
            minted: std::sync::Mutex::new(HashMap::new()),
        };
        let first = ctx.cover_url("cover-a");
        assert_eq!(ctx.cover_url("cover-a"), first);
        assert_eq!(ctx.minted.lock().expect("minted lock").len(), 1);
        let other = ctx.cover_url("cover-b");
        assert_ne!(other, first);
        assert_eq!(ctx.minted.lock().expect("minted lock").len(), 2);
        assert_eq!(ctx.url_for(Some("cover-a")), Some(first));
        assert_eq!(ctx.url_for(None), None);
    }

    /// A guest-credited track counts for the guest artist even
    /// though the album artist owns the album: the guest owns no
    /// album, so only a credited-track scan can find the play.
    #[test]
    fn top_tracks_include_guest_credited_tracks() {
        let mut guest_track = test_track("Guest Song", "Guest Singer", "Zoo");
        guest_track.album_artist = Some("Beta Band".to_string());
        guest_track.duration_secs = Some(120);
        let mut band_track = test_track("Band Song", "Beta Band", "Zoo");
        band_track.duration_secs = Some(130);
        let entries = vec![
            entry("/lib/Beta Band/Zoo/01 - Guest Song.mp3", guest_track),
            entry("/lib/Beta Band/Zoo/02 - Band Song.mp3", band_track),
        ];
        let index = Arc::new(MusicIndex::build(
            &entries,
            &[MusicScanDir {
                path: "/lib".to_string(),
                name: String::new(),
                content_type: LibraryContentType::Music,
                recursive: true,
                name_pattern: String::new(),
            }],
            "The",
        ));
        let track_id = |title: &str| {
            index.tracks().iter().find(|track| track.title.as_ref() == title).expect("fixture track").id.to_string()
        };
        let artist_id = |name: &str| {
            index.artists().iter().find(|artist| artist.name.as_ref() == name).expect("fixture artist").id.to_string()
        };
        let (guest_id, band_id) = (artist_id("Guest Singer"), artist_id("Beta Band"));
        let (guest_track_id, band_track_id) = (track_id("Guest Song"), track_id("Band Song"));
        let view = MusicView::build(
            Arc::clone(&index),
            Arc::new(TargetMusicSet::new([guest_track_id.clone(), band_track_id.clone()])),
        );
        let guest = view.artist_by_id(&guest_id).expect("guest is a visible artist");
        assert_eq!(guest.album_ids.len(), 0, "the guest owns no album");
        let mut data = UserStateData::default();
        data.set_play(guest_track_id.clone(), PlayStat { count: 7, last_ms: 3000 });
        data.set_play(band_track_id.clone(), PlayStat { count: 5, last_ms: 2000 });
        let (guest_ids, guest_total, guest_revision) = top_track_ids(&view, &data, &guest_id, usize::MAX);
        assert_eq!(guest_ids, vec![Arc::from(guest_track_id.as_str())]);
        assert_eq!(guest_total, 1);
        assert_ne!(guest_revision, 0, "a known ranking answers a nonzero token");
        let (band_ids, band_total, band_revision) = top_track_ids(&view, &data, &band_id, usize::MAX);
        assert_eq!(
            band_ids,
            vec![Arc::from(guest_track_id.as_str()), Arc::from(band_track_id.as_str())],
            "the album artist is credited on both tracks and ranks by plays"
        );
        assert_eq!(band_total, 2);
        let (limited_ids, limited_total, limited_revision) = top_track_ids(&view, &data, &guest_id, 0);
        assert_eq!(limited_ids.len(), 0, "a zero limit returns no rows");
        assert_eq!(limited_total, 1);
        assert_eq!(limited_revision, guest_revision, "the token covers the whole ranking, not the returned page");
        data.set_play(band_track_id.clone(), PlayStat { count: 9, last_ms: 4000 });
        let (_, _, changed_revision) = top_track_ids(&view, &data, &band_id, 1);
        assert_ne!(changed_revision, band_revision, "a play change moves the ranking token");
    }

    /// Swapping ranks two and three at the same play total moves
    /// the token and the second track while the leader stays put.
    #[test]
    fn top_tracks_token_tracks_a_rank_swap_below_the_leader() {
        let mut guest_track = test_track("Guest Song", "Guest Singer", "Zoo");
        guest_track.album_artist = Some("Beta Band".to_string());
        guest_track.duration_secs = Some(120);
        let mut band_track = test_track("Band Song", "Beta Band", "Zoo");
        band_track.duration_secs = Some(130);
        let mut third_track = test_track("Third Song", "Beta Band", "Zoo");
        third_track.duration_secs = Some(140);
        let entries = vec![
            entry("/lib/Beta Band/Zoo/01 - Guest Song.mp3", guest_track),
            entry("/lib/Beta Band/Zoo/02 - Band Song.mp3", band_track),
            entry("/lib/Beta Band/Zoo/03 - Third Song.mp3", third_track),
        ];
        let index = Arc::new(MusicIndex::build(
            &entries,
            &[MusicScanDir {
                path: "/lib".to_string(),
                name: String::new(),
                content_type: LibraryContentType::Music,
                recursive: true,
                name_pattern: String::new(),
            }],
            "The",
        ));
        let track_id = |title: &str| {
            index.tracks().iter().find(|track| track.title.as_ref() == title).expect("fixture track").id.to_string()
        };
        let artist_id = |name: &str| {
            index.artists().iter().find(|artist| artist.name.as_ref() == name).expect("fixture artist").id.to_string()
        };
        let band_id = artist_id("Beta Band");
        let (guest_track_id, band_track_id, third_track_id) =
            (track_id("Guest Song"), track_id("Band Song"), track_id("Third Song"));
        let view = MusicView::build(
            Arc::clone(&index),
            Arc::new(TargetMusicSet::new([guest_track_id.clone(), band_track_id.clone(), third_track_id.clone()])),
        );
        let mut data = UserStateData::default();
        data.set_play(guest_track_id.clone(), PlayStat { count: 7, last_ms: 3000 });
        data.set_play(band_track_id.clone(), PlayStat { count: 5, last_ms: 2000 });
        data.set_play(third_track_id.clone(), PlayStat { count: 3, last_ms: 1000 });
        let (ids, total, token) = top_track_ids(&view, &data, &band_id, usize::MAX);
        assert_eq!(
            ids,
            vec![
                Arc::from(guest_track_id.as_str()),
                Arc::from(band_track_id.as_str()),
                Arc::from(third_track_id.as_str())
            ],
            "plays 7, 5, 3 rank guest, band, third"
        );
        assert_eq!(total, 3);
        assert_ne!(token, 0, "a known ranking answers a nonzero token");
        // Swap ranks two and three at the same total (5 + 3 = 3 + 5);
        // the leader keeps its 7 plays.
        data.set_play(band_track_id.clone(), PlayStat { count: 3, last_ms: 2000 });
        data.set_play(third_track_id.clone(), PlayStat { count: 5, last_ms: 1000 });
        let (swapped_ids, swapped_total, swapped_token) = top_track_ids(&view, &data, &band_id, usize::MAX);
        assert_eq!(swapped_total, 3, "the swap keeps the ranking total");
        assert_ne!(swapped_token, token, "a rank swap below the leader moves the token");
        assert_eq!(
            swapped_ids,
            vec![
                Arc::from(guest_track_id.as_str()),
                Arc::from(third_track_id.as_str()),
                Arc::from(band_track_id.as_str())
            ],
            "the second track becomes the former third at the fixed leader"
        );
    }

    #[tokio::test]
    async fn playlists_own_only_listing_excludes_other_owners() {
        let env = setup_env().await;
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists?own=true").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 2);
        assert_eq!(item_ids(&body), vec!["pl-mine", "pl-alice-public"]);
        assert_eq!(body["items"][0]["song_count"], 2);
        assert_eq!(body["items"][0]["revision"], 0);
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists?own=false").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 3, "without own=true the public playlists join again");
    }

    #[tokio::test]
    async fn album_and_artist_details_page_their_sections() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (status, body) =
            get(&env.state, &env.alice, &format!("/api/v1/me/music/albums/{}?offset=1&limit=1", ids.abbey_album)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["tracks_total"], 2);
        assert_eq!(titles(body["tracks"].as_array().expect("tracks")), vec!["Abbey Two"]);
        let (status, body) =
            get(&env.state, &env.alice, &format!("/api/v1/me/music/albums/{}?offset=2&limit=1", ids.abbey_album)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["tracks_total"], 2);
        assert_eq!(body["tracks"], serde_json::json!([]));

        let (status, body) = get(
            &env.state,
            &env.alice,
            &format!("/api/v1/me/music/artists/{}?albums_offset=1&albums_limit=1", ids.beta_artist),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["albums_total"], 1);
        assert_eq!(body["albums"], serde_json::json!([]));
        assert_eq!(body["top_tracks_total"], 2);
        assert_eq!(titles(body["top_tracks"].as_array().expect("top tracks")), vec!["Alpha Song", "Zulu Song"]);
    }

    #[tokio::test]
    async fn artist_top_tracks_revision_tracks_the_ranking_across_pages() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (_, body) =
            get(&env.state, &env.alice, &format!("/api/v1/me/music/artists/{}?offset=0&limit=1", ids.beta_artist))
                .await;
        let revision = body["top_tracks_revision"].as_u64().expect("ranking token in the artist answer");
        assert_ne!(revision, 0, "the artist answer carries a known ranking token");
        let (_, body) =
            get(&env.state, &env.alice, &format!("/api/v1/me/music/artists/{}?offset=1&limit=1", ids.beta_artist))
                .await;
        assert_eq!(
            body["top_tracks_revision"].as_u64(),
            Some(revision),
            "the next top-track page binds to the same ranking snapshot"
        );
        let (_, body) = get(
            &env.state,
            &env.alice,
            &format!("/api/v1/me/music/artists/{}?albums_offset=1&albums_limit=1", ids.beta_artist),
        )
        .await;
        assert_eq!(
            body["top_tracks_revision"].as_u64(),
            Some(revision),
            "album paging alone keeps the ranking snapshot"
        );
        // The leader keeps its seeded plays (alpha count 4); only
        // the track below it moves (zulu count 2 to 3, still
        // second). The token must still change.
        env.state
            .subsonic_users
            .update("music:alice-id", |data| {
                data.set_play(ids.zulu.clone(), PlayStat { count: 3, last_ms: 9_999_999 });
                Ok(())
            })
            .await
            .expect("play commit");
        let (_, body) =
            get(&env.state, &env.alice, &format!("/api/v1/me/music/artists/{}?offset=1&limit=1", ids.beta_artist))
                .await;
        let new_revision =
            body["top_tracks_revision"].as_u64().expect("the next page carries its ranking token as a required value");
        assert_ne!(new_revision, 0, "the next page answers a nonzero token");
        assert_ne!(new_revision, revision, "a change below the leader answers a new token on the next page");
        assert_eq!(
            titles(body["top_tracks"].as_array().expect("top tracks")),
            vec!["Zulu Song"],
            "the second track stays zulu below the fixed leader"
        );
        assert_eq!(body["top_tracks_total"], 2, "the ranking total stays at the same value");
        let (_, body) =
            get(&env.state, &env.alice, &format!("/api/v1/me/music/artists/{}?offset=0&limit=1", ids.beta_artist))
                .await;
        assert_eq!(
            titles(body["top_tracks"].as_array().expect("top tracks")),
            vec!["Alpha Song"],
            "the leader keeps its seeded plays and stays first"
        );
        assert_eq!(
            body["top_tracks_revision"].as_u64().expect("the first page carries its ranking token as a required value"),
            new_revision,
            "the first page returns the exact new token the next page answered"
        );
    }

    #[tokio::test]
    async fn search_sections_are_exact_and_limited_per_section() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/search?q=abbey").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(titles(body["songs"].as_array().expect("songs")), vec!["Abbey One", "Abbey Two"]);
        assert_eq!(body["songs_total"], 2);
        assert_eq!(body["albums"][0]["id"], ids.abbey_album);
        assert_eq!(body["albums_total"], 1);
        assert_eq!(body["artists_total"], 0);
        assert_eq!(body["artists"], serde_json::json!([]));

        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/search?q=alpha&limit=1").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["songs_total"], 3, "Abbey tracks match by artist name");
        assert_eq!(body["songs"].as_array().expect("songs").len(), 1);
        assert_eq!(body["albums_total"], 1);
        assert_eq!(body["albums"].as_array().expect("albums").len(), 1);
        assert_eq!(body["artists_total"], 1);
        assert_eq!(body["artists"][0]["id"], ids.alpha_artist);

        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/search?q=o").await;
        assert_eq!(status, StatusCode::OK, "one character is enough: {body}");
        assert_eq!(body["songs_total"], 5);
    }

    #[tokio::test]
    async fn home_shelves_are_exact_for_the_seeded_history() {
        let env = setup_env().await;
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/home").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            titles(body["quick_picks"].as_array().expect("quick picks")),
            vec!["Zulu Song", "Abbey Two", "Abbey One", "Middle Song", "Alpha Song"],
            "weight 2, then 1, then 3 plays at 28 days (0.75), then 10 and 14 day old plays"
        );
        let listen_names: Vec<&str> = body["listen_again"]
            .as_array()
            .expect("listen again")
            .iter()
            .map(|item| item["name"].as_str().expect("name"))
            .collect();
        assert_eq!(listen_names, vec!["Abbey", "Zoo", "Middle"]);
        assert_eq!(
            titles(body["forgotten_favourites"].as_array().expect("forgotten")),
            vec!["Abbey One", "Alpha Song", "Abbey Two"]
        );
        let added_names: Vec<&str> = body["recently_added"]
            .as_array()
            .expect("recently added")
            .iter()
            .map(|item| item["name"].as_str().expect("name"))
            .collect();
        assert_eq!(added_names, vec!["Zoo", "Middle", "Abbey"]);
        let genre_names: Vec<&str> = body["genres"]
            .as_array()
            .expect("genres")
            .iter()
            .map(|item| item["name"].as_str().expect("name"))
            .collect();
        assert_eq!(genre_names, vec!["Jazz", "Rock", "Pop"]);
        assert_eq!(body["genres"][0]["song_count"], 2);
    }

    #[tokio::test]
    async fn lyrics_synced_plain_and_empty_are_exact() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (status, body) = get(&env.state, &env.alice, &format!("/api/v1/me/music/lyrics/{}", ids.abbey_one)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["track_id"], ids.abbey_one);
        assert_eq!(body["synced"], true, "the timed sidecar wins over embedded text");
        assert_eq!(body["offset_ms"], 100);
        assert_eq!(
            body["lines"],
            serde_json::json!([
                { "start_ms": 1000, "value": "first" },
                { "start_ms": 2000, "value": "second" },
            ])
        );
        let (status, body) = get(&env.state, &env.alice, &format!("/api/v1/me/music/lyrics/{}", ids.abbey_two)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["synced"], false);
        assert_eq!(body["offset_ms"], 0);
        assert_eq!(body["lines"], serde_json::json!([{ "start_ms": null, "value": "plain two" }]));
        let (status, body) = get(&env.state, &env.alice, &format!("/api/v1/me/music/lyrics/{}", ids.middle)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["synced"], false);
        assert_eq!(body["lines"], serde_json::json!([]));

        // An entry that was rewritten for another file must not lend its text.
        let index = env.state.music_index.load();
        let track = index.tracks().iter().find(|track| *track.id == *ids.abbey_two).expect("fixture track");
        let tags = index.track_tags(track);
        let uuid = tags.lyrics_entry.as_deref().expect("embedded lyrics are known");
        let mut moved = entry("/elsewhere/other.mp3", test_track("Other", "Other", "Other"));
        moved.uuid = uuid.to_string();
        let MediaMetadata::Music(metadata) = &mut moved.metadata else { unreachable!() };
        metadata.lyrics = Some("foreign".to_string());
        store_test_entries(&env.state, &[moved]);
        let (status, body) = get(&env.state, &env.alice, &format!("/api/v1/me/music/lyrics/{}", ids.abbey_two)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["lines"], serde_json::json!([]));
    }

    #[test]
    fn home_ranking_with_fixed_now_gives_exact_order() {
        let lib = TempDir::new().expect("lib temp dir");
        let (index, _) = build_test_index(lib.path());
        let ids = ids_of(&index);
        let view = MusicView::build(
            Arc::new(index.clone()),
            Arc::new(TargetMusicSet::new([
                ids.abbey_one.clone(),
                ids.abbey_two.clone(),
                ids.alpha.clone(),
                ids.zulu.clone(),
                ids.middle.clone(),
            ])),
        );
        let now = 1_800_000_000_000_i64;
        let mut data = UserStateData::default();
        // Three plays 28 days old weigh 3 * 0.25 = 0.75; two fresh
        // plays weigh 2 and win. Ten plays of an invisible track
        // never rank.
        for _ in 0..3 {
            data.record_recent_play(&ids.abbey_one, now - 28 * DAY);
        }
        for _ in 0..10 {
            data.record_recent_play(&ids.other, now);
        }
        data.record_recent_play(&ids.alpha, now - 14 * DAY);
        for _ in 0..2 {
            data.record_recent_play(&ids.zulu, now);
        }
        data.set_play(ids.abbey_one.clone(), PlayStat { count: 5, last_ms: now - 70 * DAY });
        data.set_play(ids.alpha.clone(), PlayStat { count: 3, last_ms: now - 61 * DAY });
        data.set_play(ids.middle.clone(), PlayStat { count: 9, last_ms: now - 10 * DAY });
        data.set_starred(ids.abbey_one.clone(), now - 90 * DAY);
        data.set_starred(ids.abbey_two.clone(), now - 90 * DAY);
        data.set_starred(ids.middle.clone(), now - 90 * DAY);

        let titles_of = |ids: &[std::sync::Arc<str>]| -> Vec<String> {
            ids.iter().map(|id| view.track_by_id(id.as_ref()).expect("track").title.to_string()).collect()
        };
        assert_eq!(titles_of(&quick_pick_ids(&view, &data, now)), vec!["Zulu Song", "Abbey One", "Alpha Song"]);
        let album_names = |positions: &[usize]| -> Vec<String> {
            positions.iter().map(|position| view.album_by_index(*position).expect("album").name.to_string()).collect()
        };
        assert_eq!(album_names(&listen_again_album_indices(&view, &data)), vec!["Zoo", "Abbey"]);
        assert_eq!(
            titles_of(&forgotten_favourite_ids(&view, &data, now)),
            vec!["Abbey One", "Alpha Song", "Abbey Two"],
            "starred and played enough, idle for 60 days; Middle was played 10 days ago"
        );
        let recent_albums: Vec<usize> = view.albums_by_recent().iter().copied().take(RECENTLY_ADDED_CAP).collect();
        assert_eq!(album_names(&recent_albums), vec!["Zoo", "Middle", "Abbey"]);
        // A play exactly at the 60 day cutoff counts as played
        // within the window and leaves the forgotten list.
        let mut at_cutoff = data.clone();
        at_cutoff.plays.insert(ids.abbey_two.clone(), PlayStat { count: 1, last_ms: now - 60 * DAY });
        assert_eq!(titles_of(&forgotten_favourite_ids(&view, &at_cutoff, now)), vec!["Abbey One", "Alpha Song"]);
    }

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
        assert_eq!(
            header_text(&headers, "cache-control").as_deref(),
            Some("private, no-cache"),
            "range keeps the header"
        );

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
                format!(
                    "/api/v1/music/stream/tr-nope?s={alice}&token={}",
                    stream_token(&env, "music:alice-id", "tr-nope")
                ),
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
                TargetUserDto {
                    target: "empty".to_string(),
                    credentials: vec![music_user("nora", true, Some("nora-id"))],
                },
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
            call_media(&env.state, &format!("/api/v1/music/cover/{album}?s={alice}&token={stream_token_value}"), &[])
                .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "stream scope opens no cover");
        let unknown_token = create_cover_access_token(secret, "music:alice-id", "al-nope");
        let (status, _, _) =
            call_media(&env.state, &format!("/api/v1/music/cover/al-nope?s={alice}&token={unknown_token}"), &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unknown cover id");
        let foreign_token = create_cover_access_token(secret, "music:mallory-id", album);
        let mallory = subject_handle("music:mallory-id");
        let (status, _, _) =
            call_media(&env.state, &format!("/api/v1/music/cover/{album}?s={mallory}&token={foreign_token}"), &[])
                .await;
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
        assert!(!verify_bound_access_token(
            token,
            secret,
            scope::MUSIC_COVER,
            "music:mallory-id",
            &env.ids.abbey_album
        ));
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
    async fn write_actions_change_state_once_and_show_through_the_gets() {
        let env = setup_env().await;
        let ids = &env.ids;
        let alpha_play_count = |body: &serde_json::Value| {
            body["items"].as_array().expect("items").iter().find(|item| item["id"] == ids.alpha).expect("alpha")
                ["play_count"]
                .as_u64()
                .expect("play count")
        };
        let (_, songs) = get(&env.state, &env.alice, "/api/v1/me/music/songs").await;
        assert_eq!(alpha_play_count(&songs), 4, "seeded alpha plays");

        let (status, body) =
            call_jwt(&env.state, &env.alice, "PUT", &format!("/api/v1/me/music/star/track/{}", ids.alpha), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "id": ids.alpha, "kind": "track", "starred": true }));
        let (_, songs) = get(&env.state, &env.alice, "/api/v1/me/music/songs").await;
        let alpha_item = songs["items"]
            .as_array()
            .expect("items")
            .iter()
            .find(|item| item["id"] == ids.alpha)
            .expect("alpha")
            .clone();
        assert_eq!(alpha_item["starred"], true, "star visible through the song list");

        let (status, _) =
            call_jwt(&env.state, &env.alice, "PUT", &format!("/api/v1/me/music/star/album/{}", ids.abbey_album), None)
                .await;
        assert_eq!(status, StatusCode::OK);
        let (status, album) =
            get(&env.state, &env.alice, &format!("/api/v1/me/music/albums/{}", ids.abbey_album)).await;
        assert_eq!(status, StatusCode::OK, "{album}");
        assert_eq!(album["album"]["starred"], true, "album star visible");

        let (status, _) =
            call_jwt(&env.state, &env.alice, "PUT", &format!("/api/v1/me/music/star/artist/{}", ids.beta_artist), None)
                .await;
        assert_eq!(status, StatusCode::OK);
        let (status, artist) =
            get(&env.state, &env.alice, &format!("/api/v1/me/music/artists/{}", ids.beta_artist)).await;
        assert_eq!(status, StatusCode::OK, "{artist}");
        assert_eq!(artist["artist"]["starred"], true, "artist star visible");

        let (status, body) =
            call_jwt(&env.state, &env.alice, "PUT", &format!("/api/v1/me/music/star/bogus/{}", ids.alpha), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "invalid_kind" }));
        let (status, body) = call_jwt(&env.state, &env.alice, "PUT", "/api/v1/me/music/star/track/tr-nope", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "not_found" }));

        let (status, body) =
            call_jwt(&env.state, &env.alice, "DELETE", &format!("/api/v1/me/music/star/track/{}", ids.alpha), None)
                .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "id": ids.alpha, "kind": "track", "starred": false }));

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "PUT",
            &format!("/api/v1/me/music/rating/{}", ids.zulu),
            Some(serde_json::json!({ "rating": 3 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "id": ids.zulu, "rating": 3 }));
        let (_, songs) = get(&env.state, &env.alice, "/api/v1/me/music/songs").await;
        let zulu_item =
            songs["items"].as_array().expect("items").iter().find(|item| item["id"] == ids.zulu).expect("zulu").clone();
        assert_eq!(zulu_item["rating"], 3, "rating visible through the song list");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "PUT",
            &format!("/api/v1/me/music/rating/{}", ids.zulu),
            Some(serde_json::json!({ "rating": 6 })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "invalid_rating" }));
        let (status, _) = call_jwt(
            &env.state,
            &env.alice,
            "PUT",
            "/api/v1/me/music/rating/tr-nope",
            Some(serde_json::json!({ "rating": 3 })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "rating an invisible track");

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists",
            Some(serde_json::json!({ "name": "New List", "track_ids": [ids.alpha, ids.zulu] })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["name"], "New List");
        assert_eq!(body["song_count"], 2);
        assert!(body.get("items").is_none(), "the create answer carries no track page: {body}");
        let playlist_id = body["id"].as_str().expect("playlist id").to_string();
        let (status, detail) = get(&env.state, &env.alice, &format!("/api/v1/me/music/playlists/{playlist_id}")).await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(titles(detail["items"].as_array().expect("tracks")), vec!["Alpha Song", "Zulu Song"]);

        let (status, _) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists",
            Some(serde_json::json!({ "name": "Bad", "track_ids": [ids.other] })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "invisible track rejects the create");
        let (status, list) = get(&env.state, &env.alice, "/api/v1/me/music/playlists").await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list["total"], 4, "the rejected create stored nothing");

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/playlists/{playlist_id}/ops"),
            Some(serde_json::json!({
                "ops": [
                    { "op": "rename", "name": "Renamed" },
                    { "op": "set_public", "public": true },
                    { "op": "append", "track_ids": [ids.middle] },
                    { "op": "remove_at", "positions": [0, 1] },
                ]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["name"], "Renamed");
        assert_eq!(body["public"], true);
        assert_eq!(body["song_count"], 1);
        assert!(body.get("tracks").is_none(), "the ops answer carries no track list: {body}");
        assert!(body.get("items").is_none(), "the ops answer carries no item list: {body}");
        let (_, detail) = get(&env.state, &env.alice, &format!("/api/v1/me/music/playlists/{playlist_id}")).await;
        assert_eq!(titles(detail["items"].as_array().expect("tracks")), vec!["Middle Song"]);

        let (status, body) = call_jwt(
            &env.state,
            &env.mallory,
            "POST",
            &format!("/api/v1/me/music/playlists/{playlist_id}/ops"),
            Some(serde_json::json!({ "ops": [{ "op": "rename", "name": "Hacked" }] })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "non-owner edit: {body}");
        assert_eq!(body, serde_json::json!({ "error": "forbidden" }));
        let (_, detail) = get(&env.state, &env.alice, &format!("/api/v1/me/music/playlists/{playlist_id}")).await;
        assert_eq!(detail["name"], "Renamed", "the foreign edit changed nothing");

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/playlists/{playlist_id}/ops"),
            Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.zulu] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["song_count"], 2);
        assert!(body.get("tracks").is_none(), "the ops answer carries no track list: {body}");
        assert!(body.get("items").is_none(), "the ops answer carries no item list: {body}");
        let (status, _) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/playlists/{playlist_id}/ops"),
            Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.other] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "appending an invisible track");
        let (_, detail) = get(&env.state, &env.alice, &format!("/api/v1/me/music/playlists/{playlist_id}")).await;
        assert_eq!(titles(detail["items"].as_array().expect("tracks")), vec!["Middle Song", "Zulu Song"]);

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({
                "position_version": 0,
                "ops": [{ "op": "play", "track_ids": [ids.alpha, ids.zulu], "start_index": 1 }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 1, "created_entry_ids": [1, 2], "position_version": 1 }));
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "PUT",
            "/api/v1/me/music/queue/position",
            Some(serde_json::json!({ "revision": 1, "entry_id": 2, "position_ms": 42000, "position_version": 1 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            serde_json::json!({ "revision": 1, "entry_id": 2, "position_ms": 42000, "position_version": 2 })
        );
        let expected_queue_ids = vec![ids.alpha.clone(), ids.zulu.clone()];
        let expected_titles = vec!["Alpha Song".to_string(), "Zulu Song".to_string()];
        let assert_queue = |queue: &serde_json::Value| {
            let entries = queue["entries"].as_array().expect("queue entries");
            let tracks: Vec<serde_json::Value> = entries.iter().map(|entry| entry["track"].clone()).collect();
            assert_eq!(queue["revision"], 1);
            assert_eq!(queue["total"], 2);
            assert_eq!(queue["current_entry_id"], 2);
            assert_eq!(item_ids(&serde_json::json!({ "items": tracks })), expected_queue_ids);
            assert_eq!(titles(&tracks), expected_titles);
            assert_eq!(entries[0]["entry_id"], 1);
            assert_eq!(entries[1]["entry_id"], 2);
            assert_eq!(queue["current_index"], 1);
            assert_eq!(queue["position_ms"], 42000);
            assert!(tracks[0]["cover_url"].is_null(), "queue tracks carry cover_url: {queue}");
            assert!(queue.get("track_ids").is_none(), "queue answers entries, not ids: {queue}");
        };
        let (status, queue) = get(&env.state, &env.alice, "/api/v1/me/music/queue").await;
        assert_eq!(status, StatusCode::OK, "{queue}");
        assert_queue(&queue);
        let (status, _) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [{ "op": "play", "track_ids": [ids.alpha], "start_index": 5 }] })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "start index out of range");
        let (status, _) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.other] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "queue with an invisible track");
        let (_, queue) = get(&env.state, &env.alice, "/api/v1/me/music/queue").await;
        assert_queue(&queue);
        assert_eq!(queue["current_index"], 1, "rejected queue edits stored nothing");

        let before = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        let recent_before = before.recent_plays.len();
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
            Some(serde_json::json!({ "time_ms": 1234 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body["playback_id"].as_str().is_some_and(|id| id.starts_with("web-")),
            "a client without an attempt gets one minted: {body}"
        );
        let after_now = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(after_now.recent_plays.len(), recent_before, "now playing counts no play");

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
            Some(serde_json::json!({ "time_ms": 5000 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(after.recent_plays.len(), recent_before + 1, "scrobble appends exactly one play");
        assert_eq!(
            after.recent_plays.first(),
            Some(&(ids.alpha.clone(), 5000)),
            "a backdated play sorts by its time, not its arrival"
        );
        let (_, songs) = get(&env.state, &env.alice, "/api/v1/me/music/songs").await;
        assert_eq!(alpha_play_count(&songs), 5, "scrobble counts one play");

        let (status, _) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/scrobble/{}", ids.other),
            Some(serde_json::json!({ "time_ms": 5000 })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "scrobble outside the target");
        let (status, _) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/now-playing/tr-nope",
            Some(serde_json::json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "now playing an unknown track");

        let (status, _) =
            call_jwt(&env.state, &env.alice, "DELETE", &format!("/api/v1/me/music/playlists/{playlist_id}"), None)
                .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, body) = get(&env.state, &env.alice, &format!("/api/v1/me/music/playlists/{playlist_id}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "deleted playlist: {body}");
    }

    #[test]
    fn media_base_keeps_the_configured_prefix() {
        assert_eq!(media_base_from_path("/api/v1/me/music/albums"), "/api/v1/music");
        assert_eq!(media_base_from_path("/api/v1/me/music/tracks/t1/stream-url"), "/api/v1/music");
        assert_eq!(media_base_from_path("/me/musicbox/api/v1/me/music/albums"), "/me/musicbox/api/v1/music");
        assert_eq!(
            media_base_from_path("/me/musicbox/api/v1/me/music/tracks/t1/stream-url"),
            "/me/musicbox/api/v1/music"
        );
        assert_eq!(media_base_from_path("/me/music/api/v1/me/music/albums"), "/me/music/api/v1/music");
        assert_eq!(media_base_from_path("/other"), "/api/v1/music");
        assert_eq!(media_base_from_path("/api/v1/admin/music/musiconly/albums"), "/api/v1/admin-music");
        assert_eq!(
            media_base_from_path("/me/musicbox/api/v1/admin/music/musiconly/albums"),
            "/me/musicbox/api/v1/admin-music"
        );
        assert_eq!(
            media_base_from_path("/me/music/api/v1/admin/music/musiconly/tracks/t1/stream-url"),
            "/me/music/api/v1/admin-music"
        );
        assert_eq!(
            media_base_from_path("/api/v1/admin/music/prefix/api/v1/me/music/albums"),
            "/api/v1/admin/music/prefix/api/v1/music"
        );
        assert_eq!(
            media_base_from_path("/api/v1/me/music/prefix/api/v1/admin/music/musiconly/albums"),
            "/api/v1/me/music/prefix/api/v1/admin-music"
        );
    }

    #[tokio::test]
    async fn music_json_responses_carry_private_no_store() {
        let env = setup_env().await;
        let (status, headers, _) = get_raw(&env.state, &env.alice, "/api/v1/me/music/radio", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(header_text(&headers, "cache-control").as_deref(), Some("private, no-store"));

        let (status, headers, _) = get_raw(&env.state, &env.alice, "/api/v1/me/music/songs", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(header_text(&headers, "cache-control").as_deref(), Some("private, no-store"));

        let reader = admin_token(&env, Permission::PlaylistRead);
        let admin_router = axum::Router::new()
            .nest("/api/v1", admin_music_api_register_with_permissions(&env.state))
            .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
            .with_state(Arc::clone(&env.state));
        let stream_uri = format!("/api/v1/admin/music/musiconly/tracks/{}/stream-url", env.ids.abbey_one);
        for uri in ["/api/v1/admin/music/musiconly/songs".to_string(), stream_uri] {
            let request = Request::builder()
                .method("GET")
                .uri(&uri)
                .header("Authorization", format!("Bearer {reader}"))
                .body(Body::empty())
                .expect("request builds");
            let response = admin_router.clone().oneshot(request).await.expect("router answers");
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
            assert_eq!(header_text(response.headers(), "cache-control").as_deref(), Some("private, no-store"), "{uri}");
        }
    }

    #[tokio::test]
    async fn music_permission_rejections_carry_private_no_store() {
        let env = setup_env().await;
        let admin_router = axum::Router::new()
            .nest("/api/v1", admin_music_api_register_with_permissions(&env.state))
            .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
            .with_state(Arc::clone(&env.state));
        let uri = "/api/v1/admin/music/musiconly/songs";

        let request = Request::builder().method("GET").uri(uri).body(Body::empty()).expect("request builds");
        let response = admin_router.clone().oneshot(request).await.expect("router answers");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            header_text(response.headers(), "cache-control").as_deref(),
            Some("private, no-store"),
            "an unauthenticated rejection must not be shared-cacheable"
        );

        let denied = admin_token(&env, Permission::LibraryRead);
        let request = Request::builder()
            .method("GET")
            .uri(uri)
            .header("Authorization", format!("Bearer {denied}"))
            .body(Body::empty())
            .expect("request builds");
        let response = admin_router.oneshot(request).await.expect("router answers");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            header_text(response.headers(), "cache-control").as_deref(),
            Some("private, no-store"),
            "a permission rejection must not be shared-cacheable"
        );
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
        let (status, body) = call(
            format!("/me/musicbox/api/v1/me/music/tracks/{}/stream-url", env.ids.abbey_one),
            env.alice.clone(),
            None,
        )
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
            .merge(
                axum::Router::new().nest("/me/musicbox/api/v1", admin_music_api_register_with_permissions(&env.state)),
            )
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
        let stream_uri =
            format!("/api/v1/music/stream/{id}?s={handle}&token={}", stream_token(&env, "music:alice-id", id));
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
                TargetUserDto {
                    target: "empty".to_string(),
                    credentials: vec![music_user("nora", true, Some("nora-id"))],
                },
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
        let cover_token = create_cover_access_token(
            &env.state.app_config.access_token_secret,
            "music:alice-id",
            &env.ids.abbey_album,
        );
        let (status, _, _) = call_media(
            &env.state,
            &format!("/api/v1/music/cover/{}?s={handle}&token={cover_token}", env.ids.abbey_album),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "cover under the moved key");
    }

    #[tokio::test]
    async fn playlist_ops_remove_at_preserves_hidden_entries() {
        let env = setup_env().await;
        let ids = &env.ids;
        // pl-mine holds [abbey_one, other (hidden), zulu]; visible
        // position 1 is zulu, so removing it keeps the hidden entry.
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-mine/ops",
            Some(serde_json::json!({ "ops": [{ "op": "remove_at", "positions": [1] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["song_count"], 1);
        assert!(body.get("tracks").is_none(), "the ops answer carries no track list: {body}");
        assert!(body.get("items").is_none(), "the ops answer carries no item list: {body}");
        let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        let playlist = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-mine").expect("playlist");
        assert_eq!(playlist.entries, vec![ids.abbey_one.clone(), ids.other.clone()]);
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-mine/ops",
            Some(serde_json::json!({ "ops": [{ "op": "remove_at", "positions": [0] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["song_count"], 0);
        let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        let playlist = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-mine").expect("playlist");
        assert_eq!(playlist.entries, vec![ids.other.clone()]);
    }

    #[tokio::test]
    async fn queue_ops_apply_each_edit_in_order() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (alpha, zulu, middle) = (ids.alpha.clone(), ids.zulu.clone(), ids.middle.clone());
        let (abbey_one, abbey_two) = (ids.abbey_one.clone(), ids.abbey_two.clone());
        let snapshot = |env: &Env| {
            let state = env.state.clone();
            async move { state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot") }
        };
        let tracks_of = |data: &UserStateData| {
            data.play_queue.entries.iter().map(|entry| entry.track_id.clone()).collect::<Vec<String>>()
        };
        let entry_ids_of =
            |data: &UserStateData| data.play_queue.entries.iter().map(|entry| entry.entry_id).collect::<Vec<u64>>();

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [alpha, zulu] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 1, "created_entry_ids": [1, 2], "position_version": 0 }));

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [{ "op": "insert_after", "entry_id": 1, "track_ids": [middle] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 2, "created_entry_ids": [3], "position_version": 0 }));
        let data = snapshot(&env).await;
        assert_eq!(tracks_of(&data), vec![ids.alpha.clone(), ids.middle.clone(), ids.zulu.clone()]);
        assert_eq!(entry_ids_of(&data), vec![1, 3, 2]);

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [{ "op": "insert_after", "entry_id": null, "track_ids": [abbey_one] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 3, "created_entry_ids": [4], "position_version": 0 }));
        let data = snapshot(&env).await;
        assert_eq!(
            tracks_of(&data),
            vec![ids.abbey_one.clone(), ids.alpha.clone(), ids.middle.clone(), ids.zulu.clone()]
        );

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({
                "revision": 3, "position_version": 0,
                "ops": [{ "op": "set_current", "entry_id": 3, "position_ms": 7000 }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 4, "created_entry_ids": [], "position_version": 1 }));
        let data = snapshot(&env).await;
        assert_eq!(data.play_queue.current_entry_id, Some(3));
        assert_eq!(data.play_queue.position_ms, 7000);

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "revision": 4, "ops": [{ "op": "move", "entry_id": 2, "after": null }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 5, "created_entry_ids": [], "position_version": 1 }));
        let data = snapshot(&env).await;
        assert_eq!(
            tracks_of(&data),
            vec![ids.zulu.clone(), ids.abbey_one.clone(), ids.alpha.clone(), ids.middle.clone()]
        );
        assert_eq!(entry_ids_of(&data), vec![2, 4, 1, 3], "a move keeps the entry ids");
        assert_eq!(data.play_queue.current_entry_id, Some(3), "the current entry survives the move");

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [{ "op": "remove", "entry_ids": [4] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 6, "created_entry_ids": [], "position_version": 1 }));
        let data = snapshot(&env).await;
        assert_eq!(tracks_of(&data), vec![ids.zulu.clone(), ids.alpha.clone(), ids.middle.clone()]);
        assert_eq!(entry_ids_of(&data), vec![2, 1, 3]);

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({
                "position_version": 1,
                "ops": [{ "op": "play", "track_ids": [ids.alpha.clone(), abbey_two], "start_index": 1 }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 7, "created_entry_ids": [5, 6], "position_version": 2 }));
        let data = snapshot(&env).await;
        assert_eq!(tracks_of(&data), vec![ids.alpha.clone(), ids.abbey_two.clone()]);
        assert_eq!(data.play_queue.current_entry_id, Some(6));
        assert_eq!(data.play_queue.position_ms, 0);

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "position_version": 2, "ops": [{ "op": "clear" }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 8, "created_entry_ids": [], "position_version": 3 }));
        let data = snapshot(&env).await;
        assert_eq!(data.play_queue.entries.len(), 0, "clear stored no entries");
        assert_eq!(data.play_queue.current_entry_id, None);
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

    /// A stored queue with entry ids 1..n in the given order.
    fn queue_of(track_ids: &[String], current: Option<u64>, position_ms: i64, revision: u64) -> QueueData {
        let mut queue = QueueData::default();
        for track_id in track_ids {
            queue.push_entry(track_id);
        }
        queue.current_entry_id = current;
        queue.position_ms = position_ms;
        queue.revision = revision;
        queue
    }

    async fn seed_queue(env: &Env, queue: QueueData) {
        env.state
            .subsonic_users
            .update("music:alice-id", |data| {
                data.replace_queue(queue);
                Ok(())
            })
            .await
            .expect("seed queue");
    }

    fn stored_tracks(data: &UserStateData) -> Vec<String> {
        data.play_queue.entries.iter().map(|entry| entry.track_id.clone()).collect()
    }

    fn stored_entry_ids(data: &UserStateData) -> Vec<u64> {
        data.play_queue.entries.iter().map(|entry| entry.entry_id).collect()
    }

    #[tokio::test]
    async fn queue_ops_are_atomic_and_position_writes_never_bump_the_revision() {
        let env = setup_env().await;
        let ids = &env.ids;
        seed_queue(&env, queue_of(&[ids.alpha.clone(), ids.zulu.clone()], Some(1), 100, 3)).await;

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [
                    { "op": "append", "track_ids": [ids.alpha] },
                    { "op": "move", "entry_id": 99, "after": null }
                ] })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body,
            serde_json::json!({ "error": "queue_superseded", "position_version": 0 }),
            "the rejection body is exact"
        );
        let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(stored_tracks(&data), vec![ids.alpha.clone(), ids.zulu.clone()], "one bad op applies nothing");
        assert_eq!(stored_entry_ids(&data), vec![1, 2]);
        assert_eq!(data.play_queue.revision, 3);
        assert_eq!(data.play_queue.position_ms, 100);
        assert_eq!(data.play_queue.current_entry_id, Some(1));

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.other] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "not_found" }));
        let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(
            stored_tracks(&data),
            vec![ids.alpha.clone(), ids.zulu.clone()],
            "the rejected append stored nothing"
        );

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "PUT",
            "/api/v1/me/music/queue/position",
            Some(serde_json::json!({ "revision": 2, "entry_id": 1, "position_ms": 5 })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body,
            serde_json::json!({ "error": "queue_superseded", "position_version": 0 }),
            "a stale position body is exact"
        );

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "PUT",
            "/api/v1/me/music/queue/position",
            Some(serde_json::json!({ "revision": 3, "entry_id": 99, "position_ms": 5 })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body,
            serde_json::json!({ "error": "queue_superseded", "position_version": 0 }),
            "an unknown entry body is exact"
        );

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "PUT",
            "/api/v1/me/music/queue/position",
            Some(serde_json::json!({ "revision": 3, "entry_id": 2, "position_ms": 42000 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            serde_json::json!({ "revision": 3, "entry_id": 2, "position_ms": 42000, "position_version": 1 })
        );
        let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(data.play_queue.revision, 3, "a position write never bumps the revision");
        assert_eq!(data.play_queue.position_version, 1, "a position write bumps only the position version");
        assert_eq!(data.play_queue.current_entry_id, Some(2));
        assert_eq!(data.play_queue.position_ms, 42000);

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(
                serde_json::json!({ "revision": 2, "ops": [{ "op": "set_current", "entry_id": 1, "position_ms": 0 }] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body,
            serde_json::json!({ "error": "queue_superseded", "position_version": 1 }),
            "a stale set_current body is exact"
        );
        let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(data.play_queue.position_ms, 42000, "the rejected set_current stored nothing");
        assert_eq!(data.play_queue.current_entry_id, Some(2));
    }

    #[tokio::test]
    async fn queue_edits_leave_hidden_entries_until_clear_or_play() {
        let env = setup_env().await;
        let ids = &env.ids;
        let seed = || queue_of(&[ids.alpha.clone(), ids.other.clone(), ids.zulu.clone()], Some(3), 500, 4);
        seed_queue(&env, seed()).await;

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.middle] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 5, "created_entry_ids": [4], "position_version": 0 }));
        let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(
            stored_tracks(&data),
            vec![ids.alpha.clone(), ids.other.clone(), ids.zulu.clone(), ids.middle.clone()],
            "the hidden entry keeps its slot and id"
        );
        assert_eq!(stored_entry_ids(&data), vec![1, 2, 3, 4]);

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [{ "op": "remove", "entry_ids": [1] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(stored_tracks(&data), vec![ids.other.clone(), ids.zulu.clone(), ids.middle.clone()]);
        assert_eq!(stored_entry_ids(&data), vec![2, 3, 4], "removing a visible entry leaves the hidden one untouched");

        let (status, _) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [{ "op": "move", "entry_id": 4, "after": 2 }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(stored_tracks(&data), vec![ids.other.clone(), ids.middle.clone(), ids.zulu.clone()]);
        assert_eq!(stored_entry_ids(&data), vec![2, 4, 3], "moving a visible entry leaves the hidden one untouched");

        let (status, _) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "position_version": 0, "ops": [{ "op": "clear" }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert!(data.play_queue.entries.is_empty(), "clear drops hidden entries too");

        seed_queue(&env, seed()).await;
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "position_version": 0, "ops": [{ "op": "play", "track_ids": [ids.alpha], "start_index": 0 }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 5, "created_entry_ids": [4], "position_version": 1 }));
        let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(stored_tracks(&data), vec![ids.alpha.clone()], "play drops hidden entries too");
        assert_eq!(data.play_queue.current_entry_id, Some(4));
    }

    #[tokio::test]
    async fn queue_get_pages_visible_entries_and_around_current() {
        let env = setup_env().await;
        let ids = &env.ids;
        seed_queue(
            &env,
            queue_of(
                &[ids.alpha.clone(), ids.other.clone(), ids.abbey_one.clone(), ids.zulu.clone(), ids.middle.clone()],
                Some(4),
                9000,
                9,
            ),
        )
        .await;
        let page_ids = |page: &serde_json::Value| {
            page["entries"]
                .as_array()
                .expect("entries")
                .iter()
                .map(|entry| entry["entry_id"].as_u64().expect("entry id"))
                .collect::<Vec<u64>>()
        };
        let page_tracks = |page: &serde_json::Value| {
            page["entries"]
                .as_array()
                .expect("entries")
                .iter()
                .map(|entry| entry["track"]["id"].as_str().expect("track id").to_string())
                .collect::<Vec<String>>()
        };

        let (status, page) = get(&env.state, &env.alice, "/api/v1/me/music/queue?offset=0&limit=2").await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["revision"], 9);
        assert_eq!(page["total"], 4, "the total counts visible entries only");
        assert_eq!(page["current_entry_id"], 4);
        assert_eq!(page["current_index"], 2);
        assert_eq!(page["position_ms"], 9000);
        assert_eq!(page["offset"], 0);
        assert_eq!(page["limit"], 2);
        assert_eq!(page_ids(&page), vec![1, 3]);
        assert_eq!(page_tracks(&page), vec![ids.alpha.clone(), ids.abbey_one.clone()]);

        let (status, page) = get(&env.state, &env.alice, "/api/v1/me/music/queue?offset=2&limit=2").await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page_ids(&page), vec![4, 5]);
        assert_eq!(page_tracks(&page), vec![ids.zulu.clone(), ids.middle.clone()]);

        let (status, page) = get(&env.state, &env.alice, "/api/v1/me/music/queue?offset=4&limit=2").await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["total"], 4);
        assert_eq!(page_ids(&page), Vec::<u64>::new());

        let (status, page) = get(&env.state, &env.alice, "/api/v1/me/music/queue?around=current&limit=2").await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["offset"], 2, "the around page holds the current entry");
        assert_eq!(page_ids(&page), vec![4, 5]);
        assert_eq!(page["current_index"], 2);

        let (status, page) = get(&env.state, &env.alice, "/api/v1/me/music/queue").await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["limit"], 100, "the default queue limit is 100");
        assert_eq!(page_ids(&page), vec![1, 3, 4, 5]);

        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/queue?limit=0").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "invalid_limit" }));
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/queue?offset=x").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "invalid_offset" }));
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/queue?around=elsewhere").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "invalid_around" }));
    }

    #[tokio::test]
    async fn queue_ops_over_the_limit_answer_400_and_store_nothing() {
        let env = setup_env().await;
        let ids = &env.ids;
        let mut queue = QueueData::default();
        for _ in 0..5000 {
            queue.push_entry(&ids.alpha);
        }
        queue.current_entry_id = Some(1);
        queue.revision = 2;
        seed_queue(&env, queue).await;

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.alpha] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "limit" }), "the limit body is exact");
        let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(data.play_queue.entries.len(), 5000, "the rejected append stored nothing");
        assert_eq!(data.play_queue.revision, 2);
        assert_eq!(data.play_queue.next_entry_id, 5001);
    }

    #[tokio::test]
    async fn queue_get_answers_the_same_page_as_cbor_on_accept() {
        let env = setup_env().await;
        let ids = &env.ids;
        seed_queue(&env, queue_of(&[ids.alpha.clone(), ids.zulu.clone()], Some(2), 42, 5)).await;

        let (status, json_page) = get(&env.state, &env.alice, "/api/v1/me/music/queue").await;
        assert_eq!(status, StatusCode::OK, "{json_page}");
        let expected: MusicQueuePageDto = serde_json::from_value(json_page.clone()).expect("json page parses");
        assert_eq!(expected.revision, 5);
        assert_eq!(expected.total, 2);
        assert_eq!(expected.current_entry_id, Some(2));
        assert_eq!(expected.current_index, Some(1));
        assert_eq!(expected.entries.len(), 2);
        assert_eq!(expected.entries[0].entry_id, 1);
        assert_eq!(expected.entries[0].track.id, ids.alpha);
        assert_eq!(expected.entries[1].entry_id, 2);
        assert_eq!(expected.entries[1].track.id, ids.zulu);

        let request = Request::builder()
            .method("GET")
            .uri("/api/v1/me/music/queue")
            .header("Authorization", format!("Bearer {}", env.alice))
            .header("Accept", "application/cbor")
            .body(Body::empty())
            .expect("request builds");
        let response = router(&env.state).oneshot(request).await.expect("router answers");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            header_text(response.headers(), "content-type").as_deref(),
            Some("application/cbor"),
            "the CBOR accept negotiates a CBOR answer"
        );
        let bytes = to_bytes(response.into_body(), 10_000_000).await.expect("body reads");
        let page: MusicQueuePageDto = shared::utils::bin_deserialize(&bytes).expect("cbor page parses");
        assert_eq!(page, expected, "CBOR and JSON carry the same page");
    }

    #[tokio::test]
    async fn albums_list_answers_the_same_page_as_json_and_cbor_and_streams() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (status, headers, bytes) = get_raw(&env.state, &env.alice, "/api/v1/me/music/albums", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(header_text(&headers, "content-type").as_deref(), Some("application/json"));
        assert!(headers.get("content-length").is_none(), "the album page streams without a content length");
        let json_page: MusicPageDto<MusicAlbumDto> = serde_json::from_slice(&bytes).expect("json albums parse");
        assert_eq!(json_page.total, 3);
        assert_eq!(json_page.seed, None);
        assert_eq!(
            json_page.items.iter().map(|album| album.id.clone()).collect::<Vec<_>>(),
            vec![ids.abbey_album.clone(), ids.middle_album.clone(), ids.zoo_album.clone()]
        );

        let (status, headers, bytes) =
            get_raw(&env.state, &env.alice, "/api/v1/me/music/albums", Some("application/cbor")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(header_text(&headers, "content-type").as_deref(), Some("application/cbor"));
        assert!(headers.get("content-length").is_none(), "the CBOR album page streams too");
        let cbor_page: MusicPageDto<MusicAlbumDto> = shared::utils::bin_deserialize(&bytes).expect("cbor albums parse");
        assert_eq!(cbor_page, json_page, "CBOR and JSON carry the same album page");

        let (status, _, bytes) =
            get_raw(&env.state, &env.alice, "/api/v1/me/music/albums?sort=random&seed=42", Some("application/cbor"))
                .await;
        assert_eq!(status, StatusCode::OK);
        let seeded: MusicPageDto<MusicAlbumDto> = shared::utils::bin_deserialize(&bytes).expect("seeded cbor parses");
        assert_eq!(seeded.seed, Some(42), "the random page carries its seed on the streamed answer");
        assert_eq!(seeded.total, 3);
        assert_eq!(seeded.items.len(), 3);
    }

    #[tokio::test]
    async fn songs_list_answers_the_same_page_as_json_and_cbor() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (status, headers, bytes) = get_raw(&env.state, &env.alice, "/api/v1/me/music/songs?sort=title", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(header_text(&headers, "content-type").as_deref(), Some("application/json"));
        assert!(headers.get("content-length").is_none(), "the song page streams without a content length");
        let json_page: MusicPageDto<MusicTrackDto> = serde_json::from_slice(&bytes).expect("json songs parse");
        assert_eq!(json_page.total, 5);
        assert_eq!(
            json_page.items.iter().map(|track| track.id.clone()).collect::<Vec<_>>(),
            vec![ids.abbey_one.clone(), ids.abbey_two.clone(), ids.alpha.clone(), ids.middle.clone(), ids.zulu.clone()]
        );

        let (status, headers, bytes) =
            get_raw(&env.state, &env.alice, "/api/v1/me/music/songs?sort=title", Some("application/cbor")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(header_text(&headers, "content-type").as_deref(), Some("application/cbor"));
        let cbor_page: MusicPageDto<MusicTrackDto> = shared::utils::bin_deserialize(&bytes).expect("cbor songs parse");
        assert_eq!(cbor_page, json_page, "CBOR and JSON carry the same song page");
    }

    #[tokio::test]
    async fn search_answers_the_same_sections_as_json_and_cbor() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (status, headers, bytes) = get_raw(&env.state, &env.alice, "/api/v1/me/music/search?q=abbey", None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(headers.get("content-length").is_none(), "the search answer streams");
        let json_search: MusicSearchDto = serde_json::from_slice(&bytes).expect("json search parses");
        assert_eq!(json_search.songs_total, 2);
        assert_eq!(json_search.albums_total, 1);
        assert_eq!(json_search.artists_total, 0);
        assert_eq!(
            json_search.songs.iter().map(|track| track.id.clone()).collect::<Vec<_>>(),
            vec![ids.abbey_one.clone(), ids.abbey_two.clone()]
        );

        let (status, headers, bytes) =
            get_raw(&env.state, &env.alice, "/api/v1/me/music/search?q=abbey", Some("application/cbor")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(header_text(&headers, "content-type").as_deref(), Some("application/cbor"));
        let cbor_search: MusicSearchDto = shared::utils::bin_deserialize(&bytes).expect("cbor search parses");
        assert_eq!(cbor_search, json_search, "CBOR and JSON carry the same search sections");
    }

    #[tokio::test]
    async fn playlist_detail_pages_its_tracks_and_answers_cbor() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (status, created) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists",
            Some(serde_json::json!({ "name": "Paged", "track_ids": [ids.alpha, ids.zulu, ids.middle] })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let playlist_id = created["id"].as_str().expect("created playlist id").to_string();
        assert!(created.get("items").is_none(), "the create answer carries no track page: {created}");
        assert_eq!(created["song_count"], 3);

        let uri = format!("/api/v1/me/music/playlists/{playlist_id}?offset=1&limit=1");
        let (status, headers, bytes) = get_raw(&env.state, &env.alice, &uri, None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(headers.get("content-length").is_none(), "the playlist detail streams");
        let json_detail: shared::model::MusicPlaylistDetailDto =
            serde_json::from_slice(&bytes).expect("json detail parses");
        assert_eq!(json_detail.playlist.id, playlist_id);
        assert_eq!(json_detail.playlist.song_count, 3, "the count covers the whole playlist, not the page");
        assert_eq!(json_detail.total, 3, "the total covers the whole playlist, not the page");
        assert_eq!(
            json_detail.items.iter().map(|track| track.id.clone()).collect::<Vec<_>>(),
            vec![ids.zulu.clone()],
            "offset 1 with limit 1 holds the second visible track"
        );

        let (status, headers, bytes) = get_raw(&env.state, &env.alice, &uri, Some("application/cbor")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(header_text(&headers, "content-type").as_deref(), Some("application/cbor"));
        let cbor_detail: shared::model::MusicPlaylistDetailDto =
            shared::utils::bin_deserialize(&bytes).expect("cbor detail parses");
        assert_eq!(cbor_detail, json_detail, "CBOR and JSON carry the same playlist detail");

        let (status, body) = get(&env.state, &env.alice, &format!("/api/v1/me/music/playlists/{playlist_id}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["items"].as_array().expect("items").len(), 3, "no paging params answer the default page");
        assert_eq!(body["total"], 3);
        let (status, body) =
            get(&env.state, &env.alice, &format!("/api/v1/me/music/playlists/{playlist_id}?limit=0")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, serde_json::json!({ "error": "invalid_limit" }));
    }

    #[tokio::test]
    async fn queue_remove_after_and_shuffle_after_reach_entries_outside_one_window() {
        let env = setup_env().await;
        let ids = &env.ids;
        let big_queue = || {
            let mut queue = QueueData::default();
            for _ in 0..5_000 {
                queue.push_entry(&ids.alpha);
            }
            queue.current_entry_id = Some(1);
            queue.revision = 2;
            queue
        };
        let snapshot = |env: &Env| {
            let state = env.state.clone();
            async move { state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot") }
        };

        seed_queue(&env, big_queue()).await;
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [{ "op": "remove_after", "entry_id": 2500 }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 3, "created_entry_ids": [], "position_version": 0 }));
        let data = snapshot(&env).await;
        assert_eq!(data.play_queue.entries.len(), 2500, "entries past one window page are gone too");
        assert_eq!(data.play_queue.entries.last().expect("last entry").entry_id, 2500);
        assert_eq!(data.play_queue.revision, 3);

        seed_queue(&env, big_queue()).await;
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [{ "op": "shuffle_after", "entry_id": 4990, "seed": 7 }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let data = snapshot(&env).await;
        assert_eq!(data.play_queue.entries.len(), 5000);
        assert_eq!(data.play_queue.entries[4989].entry_id, 4990, "the prefix before the anchor keeps its order");
        assert_eq!(
            data.play_queue.entries[4990..].iter().map(|entry| entry.entry_id).collect::<Vec<_>>(),
            vec![4993, 4996, 4994, 4991, 4995, 4997, 4998, 4992, 5000, 4999],
            "seed 7 shuffles the last ten entries into this exact order"
        );
        assert!(
            data.play_queue.entries.windows(2).all(|pair| pair[0].order < pair[1].order),
            "order keys stay ascending after the batch rewrite"
        );

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [{ "op": "remove_after", "entry_id": 9999 }] })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body, serde_json::json!({ "error": "queue_superseded", "position_version": 0 }));
        assert_eq!(snapshot(&env).await.play_queue.entries.len(), 5000, "the rejected edit stored nothing");
    }

    /// Fetcher double answering one canned embed result and recording
    /// every requested URL, so import tests never touch the network.
    struct FakeEmbedFetcher {
        result: std::sync::Mutex<Result<String, EmbedFetchError>>,
        seen: std::sync::Mutex<Vec<String>>,
    }

    impl FakeEmbedFetcher {
        fn new(result: Result<String, EmbedFetchError>) -> Self {
            Self { result: std::sync::Mutex::new(result), seen: std::sync::Mutex::new(Vec::new()) }
        }

        fn set(&self, result: Result<String, EmbedFetchError>) { *self.result.lock().expect("result lock") = result; }

        fn seen_urls(&self) -> Vec<String> { self.seen.lock().expect("seen lock").clone() }
    }

    impl SpotifyEmbedFetcher for FakeEmbedFetcher {
        fn fetch_embed(
            &self,
            url: &str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, EmbedFetchError>> + Send + '_>> {
            self.seen.lock().expect("seen lock").push(url.to_string());
            let result = self.result.lock().expect("result lock").clone();
            Box::pin(async move { result })
        }
    }

    /// Fetcher double that commits one playlist edit while the
    /// import fetch runs, so tests can land an edit between the
    /// revision snapshot and the save.
    struct EditingEmbedFetcher {
        state: Arc<AppState>,
        page: std::sync::Mutex<String>,
        edit: std::sync::Mutex<Option<(String, String)>>,
    }

    impl EditingEmbedFetcher {
        fn new(state: Arc<AppState>, page: String) -> Self {
            Self { state, page: std::sync::Mutex::new(page), edit: std::sync::Mutex::new(None) }
        }

        fn arm_edit(&self, playlist_id: &str, track_id: &str) {
            *self.edit.lock().expect("edit lock") = Some((playlist_id.to_string(), track_id.to_string()));
        }
    }

    impl SpotifyEmbedFetcher for EditingEmbedFetcher {
        fn fetch_embed(
            &self,
            _url: &str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, EmbedFetchError>> + Send + '_>> {
            let state = Arc::clone(&self.state);
            let page = self.page.lock().expect("page lock").clone();
            let edit = self.edit.lock().expect("edit lock").take();
            Box::pin(async move {
                if let Some((playlist_id, track_id)) = edit {
                    let _ = state
                        .subsonic_users
                        .update("music:alice-id", move |data| {
                            if let Some(playlist) =
                                data.playlists.iter_mut().find(|playlist| playlist.id == playlist_id)
                            {
                                playlist.entries.push(track_id);
                                playlist.bump_revision();
                            }
                            Ok(())
                        })
                        .await;
                }
                Ok(page)
            })
        }
    }

    /// One playlist mutation committed while an import fetch runs.
    enum FetchMutation {
        CreateForSource { playlist_id: String, entries: Vec<String> },
        ReplaceWithSuccessor { old_id: String, new_id: String, entries: Vec<String> },
        Delete { playlist_id: String },
    }

    /// Fetcher double applying one armed mutation during the fetch,
    /// so tests can change the destination between the snapshot
    /// before fetching and the save after it.
    struct MutatingEmbedFetcher {
        state: Arc<AppState>,
        page: std::sync::Mutex<String>,
        mutation: std::sync::Mutex<Option<FetchMutation>>,
    }

    impl MutatingEmbedFetcher {
        fn new(state: Arc<AppState>, page: String) -> Self {
            Self { state, page: std::sync::Mutex::new(page), mutation: std::sync::Mutex::new(None) }
        }

        fn arm(&self, mutation: FetchMutation) { *self.mutation.lock().expect("mutation lock") = Some(mutation); }

        fn source_playlist(id: &str, entries: Vec<String>) -> PlaylistData {
            PlaylistData {
                id: id.to_string(),
                name: "Concurrent".to_string(),
                comment: None,
                public: false,
                created_ms: 1,
                changed_ms: 1,
                entries,
                source_url: Some(IMPORT_PLAYLIST_SOURCE.to_string()),
                order: 99,
                revision: 1,
            }
        }
    }

    impl SpotifyEmbedFetcher for MutatingEmbedFetcher {
        fn fetch_embed(
            &self,
            _url: &str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, EmbedFetchError>> + Send + '_>> {
            let state = Arc::clone(&self.state);
            let page = self.page.lock().expect("page lock").clone();
            let mutation = self.mutation.lock().expect("mutation lock").take();
            Box::pin(async move {
                if let Some(mutation) = mutation {
                    let _ = state
                        .subsonic_users
                        .update("music:alice-id", move |data| {
                            match mutation {
                                FetchMutation::CreateForSource { playlist_id, entries } => {
                                    data.upsert_playlist(Self::source_playlist(&playlist_id, entries));
                                }
                                FetchMutation::ReplaceWithSuccessor { old_id, new_id, entries } => {
                                    data.playlists.retain(|playlist| playlist.id != old_id);
                                    data.upsert_playlist(Self::source_playlist(&new_id, entries));
                                }
                                FetchMutation::Delete { playlist_id } => {
                                    data.playlists.retain(|playlist| playlist.id != playlist_id);
                                }
                            }
                            Ok(())
                        })
                        .await;
                }
                Ok(page)
            })
        }
    }

    fn import_router_with_fetcher(state: &Arc<AppState>, fetcher: Arc<dyn SpotifyEmbedFetcher>) -> axum::Router {
        crate::api::endpoints::me_player_api::me_player_api_register("")
            .layer(axum::extract::Extension(fetcher))
            .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
            .with_state(Arc::clone(state))
    }

    async fn import_call(
        state: &Arc<AppState>,
        fake: &Arc<FakeEmbedFetcher>,
        token: &str,
        body: serde_json::Value,
    ) -> (StatusCode, HeaderMap, serde_json::Value) {
        import_call_with_fetcher(state, fake.clone(), token, body).await
    }

    async fn import_call_with_fetcher(
        state: &Arc<AppState>,
        fetcher: Arc<dyn SpotifyEmbedFetcher>,
        token: &str,
        body: serde_json::Value,
    ) -> (StatusCode, HeaderMap, serde_json::Value) {
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/me/music/import/spotify")
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("request builds");
        let response = import_router_with_fetcher(state, fetcher).oneshot(request).await.expect("router answers");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), 10_000_000).await.expect("body reads");
        let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, headers, value)
    }

    /// One embed page with the given name, kind and (title, subtitle,
    /// duration ms) tracks.
    fn spotify_page(name: &str, kind: &str, tracks: &[(&str, &str, u64)]) -> String {
        let list: Vec<serde_json::Value> = tracks
            .iter()
            .map(|(title, subtitle, duration)| {
                serde_json::json!({ "title": title, "subtitle": subtitle, "duration": duration })
            })
            .collect();
        let doc = serde_json::json!({
            "props": {"pageProps": {"state": {"data": {"entity": {"name": name, "type": kind, "trackList": list}}}}}
        });
        format!(r#"<html><head><script id="__NEXT_DATA__" type="application/json">{doc}</script></head></html>"#)
    }

    const IMPORT_PLAYLIST_ID: &str = "0123456789ABCDEFGHIJKL";
    const IMPORT_PLAYLIST_LINK: &str = "https://open.spotify.com/playlist/0123456789ABCDEFGHIJKL?si=xyz";
    const IMPORT_PLAYLIST_EMBED: &str = "https://open.spotify.com/embed/playlist/0123456789ABCDEFGHIJKL";
    const IMPORT_PLAYLIST_SOURCE: &str = "https://open.spotify.com/playlist/0123456789ABCDEFGHIJKL";

    async fn alice_playlists(env: &Env) -> Vec<PlaylistData> {
        env.state.subsonic_users.snapshot("music:alice-id").await.expect("alice state").playlists
    }

    #[tokio::test]
    async fn spotify_import_bad_links_answer_400_without_fetch_or_budget() {
        let env = setup_env().await;
        let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page("Mix", "playlist", &[]))));
        let cases: Vec<(String, &str)> = vec![
            (format!("https://example.com/playlist/{IMPORT_PLAYLIST_ID}"), "invalid_link"),
            ("https://open.spotify.com/playlist/short".to_string(), "invalid_id"),
            (format!("https://open.spotify.com/track/{IMPORT_PLAYLIST_ID}"), "unsupported_kind"),
        ];
        for (link, code) in cases {
            let (status, _, body) =
                import_call(&env.state, &fake, &env.alice, serde_json::json!({ "link": link, "preview": true })).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{code}: {body}");
            assert_eq!(body, serde_json::json!({ "error": code }));
        }
        assert!(fake.seen_urls().is_empty(), "bad links never fetch: {:?}", fake.seen_urls());
        // A bad link spends no rate budget: the next valid call passes.
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": true }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn spotify_import_second_call_within_ten_seconds_answers_429() {
        let env = setup_env().await;
        let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
            "Mix",
            "playlist",
            &[("Abbey One", "Alpha Artist", 100_000)],
        ))));
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": true }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, headers, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": true }),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "rate_limited", "retry_after_secs": 10 }));
        assert_eq!(header_text(&headers, "retry-after").as_deref(), Some("10"));
        assert_eq!(fake.seen_urls(), vec![IMPORT_PLAYLIST_EMBED.to_string()], "the 429 call never fetches");
    }

    #[tokio::test]
    async fn spotify_import_fetch_and_schema_errors_answer_502() {
        let env = setup_env().await;
        let fake = Arc::new(FakeEmbedFetcher::new(Err(EmbedFetchError::Upstream)));
        let cases: Vec<(Result<String, EmbedFetchError>, &str)> = vec![
            (Err(EmbedFetchError::Upstream), "upstream"),
            (Err(EmbedFetchError::TooLarge), "too_large"),
            (Ok("<html><body>no data here</body></html>".to_string()), "schema_changed"),
        ];
        for (result, code) in cases {
            fake.set(result);
            env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
            let (status, _, body) = import_call(
                &env.state,
                &fake,
                &env.alice,
                serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": true }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{code}: {body}");
            assert_eq!(body, serde_json::json!({ "error": code }));
        }
    }
    #[tokio::test]
    async fn spotify_import_preview_is_exact_per_target_and_saves_nothing() {
        let env = setup_env().await;
        let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
            "Morning Mix",
            "playlist",
            &[
                ("Abbey One", "Alpha Artist", 100_000),
                ("Missing Song", "Nobody", 50_000),
                ("Other Song", "Other Artist", 80_000),
                ("Abbey One", "Alpha Artist", 100_000),
            ],
        ))));
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": true }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["name"], "Morning Mix");
        assert_eq!(body["kind"], "playlist");
        assert_eq!(body["total"], 4);
        assert_eq!(body["found"], 2);
        assert_eq!(body["truncated"], false);
        assert_eq!(body["playlist_id"], serde_json::Value::Null);
        assert_eq!(body["matched"].as_array().expect("matched array").len(), 2);
        assert_eq!(body["matched"][0]["index"], 0);
        assert_eq!(body["matched"][0]["id"], env.ids.abbey_one);
        assert_eq!(body["matched"][0]["title"], "Abbey One");
        assert_eq!(body["matched"][1]["index"], 3, "a track matched twice stays twice");
        assert_eq!(body["matched"][1]["id"], env.ids.abbey_one);
        assert_eq!(
            body["missing"],
            serde_json::json!([
                { "index": 1, "title": "Missing Song", "artists": ["Nobody"], "duration_ms": 50000 },
                { "index": 2, "title": "Other Song", "artists": ["Other Artist"], "duration_ms": 80000 },
            ])
        );
        assert_eq!(fake.seen_urls(), vec![IMPORT_PLAYLIST_EMBED.to_string()]);
        let stored = alice_playlists(&env).await;
        assert_eq!(stored.len(), 2, "a preview saves nothing");
        assert!(stored.iter().all(|playlist| playlist.source_url.is_none()));

        // Mallory sees the other target: only the other-target track matches.
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.mallory,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": true }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["found"], 1);
        assert_eq!(body["matched"][0]["index"], 2);
        assert_eq!(body["matched"][0]["id"], env.ids.other);
        let missing_indexes: Vec<u64> = body["missing"]
            .as_array()
            .expect("missing array")
            .iter()
            .map(|entry| entry["index"].as_u64().expect("missing index"))
            .collect();
        assert_eq!(missing_indexes, vec![0, 1, 3]);
    }

    #[tokio::test]
    async fn spotify_import_save_creates_one_playlist_in_source_order() {
        let env = setup_env().await;
        let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
            "Morning Mix",
            "playlist",
            &[
                ("Abbey One", "Alpha Artist", 100_000),
                ("Missing Song", "Nobody", 50_000),
                ("Abbey One", "Alpha Artist", 100_000),
                ("Middle Song", "Solo", 90_000),
            ],
        ))));
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false, "playlist_name": "My Import" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 4);
        assert_eq!(body["found"], 3);
        let playlist_id = body["playlist_id"].as_str().expect("saved playlist id").to_string();
        let stored = alice_playlists(&env).await;
        assert_eq!(stored.len(), 3, "exactly one playlist was created");
        let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("saved playlist stored");
        assert_eq!(saved.name, "My Import");
        assert!(!saved.public);
        assert_eq!(
            saved.entries,
            vec![env.ids.abbey_one.clone(), env.ids.abbey_one.clone(), env.ids.middle.clone()],
            "entries keep source order and duplicates"
        );
        assert_eq!(saved.source_url.as_deref(), Some(IMPORT_PLAYLIST_SOURCE));
        let (status, detail) = get(&env.state, &env.alice, &format!("/api/v1/me/music/playlists/{playlist_id}")).await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(detail["source_url"], IMPORT_PLAYLIST_SOURCE);
        let track_ids: Vec<String> = detail["items"]
            .as_array()
            .expect("detail tracks")
            .iter()
            .map(|track| track["id"].as_str().expect("track id").to_string())
            .collect();
        assert_eq!(track_ids, saved.entries);
    }

    #[tokio::test]
    async fn spotify_import_reimport_replaces_entries_and_keeps_id_name_public() {
        let env = setup_env().await;
        let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
            "First Page",
            "playlist",
            &[("Abbey One", "Alpha Artist", 100_000)],
        ))));
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false, "playlist_name": "First Name" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let playlist_id = body["playlist_id"].as_str().expect("saved playlist id").to_string();

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/playlists/{playlist_id}/ops"),
            Some(serde_json::json!({ "ops": [{ "op": "set_public", "public": true }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["public"], true);
        assert!(body.get("tracks").is_none(), "the ops answer carries no track list: {body}");
        assert!(body.get("items").is_none(), "the ops answer carries no item list: {body}");

        fake.set(Ok(spotify_page(
            "Second Page",
            "playlist",
            &[("Middle Song", "Solo", 90_000), ("Abbey Two", "Alpha Artist", 110_000)],
        )));
        env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false, "playlist_name": "Other Name" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["playlist_id"], playlist_id, "re-import keeps the playlist id");
        assert_eq!(body["name"], "Second Page");
        let stored = alice_playlists(&env).await;
        assert_eq!(stored.len(), 3, "re-import creates no second playlist");
        let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("kept playlist stored");
        assert_eq!(saved.name, "First Name", "re-import keeps the name");
        assert!(saved.public, "re-import keeps the public flag");
        assert_eq!(saved.entries, vec![env.ids.middle.clone(), env.ids.abbey_two.clone()]);
        assert_eq!(saved.source_url.as_deref(), Some(IMPORT_PLAYLIST_SOURCE));
    }

    #[tokio::test]
    async fn spotify_import_destination_must_name_the_playlist_of_the_submitted_source() {
        let env = setup_env().await;
        let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
            "First Page",
            "playlist",
            &[("Abbey One", "Alpha Artist", 100_000)],
        ))));
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false, "playlist_name": "First Name" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let playlist_id = body["playlist_id"].as_str().expect("saved playlist id").to_string();
        let count = alice_playlists(&env).await.len();

        // A destination bound to another source answers 409 and
        // stores nothing.
        env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({
                "link": "https://open.spotify.com/album/ZYXWVUTSRQPONMLKJIHGFE",
                "preview": false,
                "destination_playlist_id": playlist_id,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "import_destination_mismatch" }));
        assert_eq!(alice_playlists(&env).await.len(), count, "the mismatched save created no playlist");

        // An unknown destination answers the same 409.
        env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({
                "link": IMPORT_PLAYLIST_LINK,
                "preview": false,
                "destination_playlist_id": "pl-nope",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "import_destination_mismatch" }));

        // The named playlist of the submitted source takes the new
        // entries and keeps its id.
        fake.set(Ok(spotify_page("Second Page", "playlist", &[("Middle Song", "Solo", 90_000)])));
        env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({
                "link": IMPORT_PLAYLIST_LINK,
                "preview": false,
                "destination_playlist_id": playlist_id,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["playlist_id"], playlist_id, "the save names the destination playlist");
        let stored = alice_playlists(&env).await;
        assert_eq!(stored.len(), count, "the bound save created no second playlist");
        let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("destination stored");
        assert_eq!(saved.entries, vec![env.ids.middle.clone()]);
    }

    #[tokio::test]
    async fn spotify_reimport_with_a_stale_destination_revision_answers_superseded() {
        let env = setup_env().await;
        let ids = &env.ids;
        let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
            "First Page",
            "playlist",
            &[("Abbey One", "Alpha Artist", 100_000)],
        ))));
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let playlist_id = body["playlist_id"].as_str().expect("saved playlist id").to_string();

        // A later edit grows the revision past the one a
        // re-import read before fetching.
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/playlists/{playlist_id}/ops"),
            Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.zulu] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["revision"], 2);
        let edited = vec![ids.abbey_one.clone(), ids.zulu.clone()];

        fake.set(Ok(spotify_page("Second Page", "playlist", &[("Middle Song", "Solo", 90_000)])));
        env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({
                "link": IMPORT_PLAYLIST_LINK,
                "preview": false,
                "destination_playlist_id": playlist_id,
                "destination_revision": 1,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
        let stored = alice_playlists(&env).await;
        let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("destination stored");
        assert_eq!(saved.entries, edited, "the superseded re-import stored nothing");
        assert_eq!(saved.revision, 2);

        // The same stale revision without a destination id
        // answers the same 409 for the playlist the source names.
        env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false, "destination_revision": 1 }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
        let stored = alice_playlists(&env).await;
        let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("destination stored");
        assert_eq!(saved.entries, edited, "the source-resolved superseded re-import stored nothing");

        // The current revision takes the new entries.
        env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({
                "link": IMPORT_PLAYLIST_LINK,
                "preview": false,
                "destination_playlist_id": playlist_id,
                "destination_revision": 2,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["playlist_id"], playlist_id);
        let stored = alice_playlists(&env).await;
        let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("destination stored");
        assert_eq!(saved.entries, vec![ids.middle.clone()]);
        assert_eq!(saved.revision, 3);

        // Without an existing playlist for the source the
        // revision blocks nothing and the save still creates.
        fake.set(Ok(spotify_page("Blue in Green", "album", &[("Abbey One", "Alpha Artist", 100_000)])));
        env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({
                "link": "https://open.spotify.com/album/ZYXWVUTSRQPONMLKJIHGFE",
                "preview": false,
                "destination_revision": 9,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["playlist_id"].as_str().is_some(), "the create save names its playlist: {body}");
    }

    #[tokio::test]
    async fn spotify_reimport_without_revision_detects_an_edit_during_fetch() {
        let env = setup_env().await;
        let ids = &env.ids;
        let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
            "First Page",
            "playlist",
            &[("Abbey One", "Alpha Artist", 100_000)],
        ))));
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let playlist_id = body["playlist_id"].as_str().expect("saved playlist id").to_string();

        // An edit landing while the fetch runs must stop a
        // destination-bound re-import that sent no revision: the
        // server snapshot predates the edit, so the commit finds
        // a newer revision and stores nothing.
        let editing = Arc::new(EditingEmbedFetcher::new(
            Arc::clone(&env.state),
            spotify_page("Second Page", "playlist", &[("Middle Song", "Solo", 90_000)]),
        ));
        editing.arm_edit(&playlist_id, &ids.zulu);
        env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
        let fetcher: Arc<dyn SpotifyEmbedFetcher> = editing.clone();
        let (status, _, body) = import_call_with_fetcher(
            &env.state,
            fetcher.clone(),
            &env.alice,
            serde_json::json!({
                "link": IMPORT_PLAYLIST_LINK,
                "preview": false,
                "destination_playlist_id": playlist_id,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
        let stored = alice_playlists(&env).await;
        let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("destination stored");
        assert_eq!(saved.entries, vec![ids.abbey_one.clone(), ids.zulu.clone()], "the edit during fetch stays intact");
        assert_eq!(saved.revision, 2);

        // The same interleaved edit stops a source-resolved
        // re-import that sent neither destination nor revision.
        editing.arm_edit(&playlist_id, &ids.middle);
        env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
        let (status, _, body) = import_call_with_fetcher(
            &env.state,
            fetcher.clone(),
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
        let stored = alice_playlists(&env).await;
        let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("destination stored");
        assert_eq!(
            saved.entries,
            vec![ids.abbey_one.clone(), ids.zulu.clone(), ids.middle.clone()],
            "the second edit during fetch stays intact"
        );
        assert_eq!(saved.revision, 3);

        // A revision sent by the client wins over the snapshot:
        // revision 1 is stale against the stored 3 even though a
        // fresh snapshot would read 3.
        fake.set(Ok(spotify_page("Second Page", "playlist", &[("Middle Song", "Solo", 90_000)])));
        env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({
                "link": IMPORT_PLAYLIST_LINK,
                "preview": false,
                "destination_playlist_id": playlist_id,
                "destination_revision": 1,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));

        // Without an interleaved edit both branches still save.
        env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({
                "link": IMPORT_PLAYLIST_LINK,
                "preview": false,
                "destination_playlist_id": playlist_id,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["playlist_id"], playlist_id);
        let stored = alice_playlists(&env).await;
        let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("destination stored");
        assert_eq!(saved.entries, vec![ids.middle.clone()]);
        assert_eq!(saved.revision, 4);

        fake.set(Ok(spotify_page("First Page", "playlist", &[("Abbey One", "Alpha Artist", 100_000)])));
        env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["playlist_id"], playlist_id);
        let stored = alice_playlists(&env).await;
        let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("destination stored");
        assert_eq!(saved.entries, vec![ids.abbey_one.clone()]);
        assert_eq!(saved.revision, 5);
    }

    #[tokio::test]
    async fn spotify_source_save_answers_superseded_when_a_playlist_appears_during_fetch() {
        let env = setup_env().await;
        let ids = &env.ids;
        let baseline = alice_playlists(&env).await.len();
        let fetcher = Arc::new(MutatingEmbedFetcher::new(
            Arc::clone(&env.state),
            spotify_page("Second Page", "playlist", &[("Middle Song", "Solo", 90_000)]),
        ));
        fetcher.arm(FetchMutation::CreateForSource {
            playlist_id: "pl-concurrent".to_string(),
            entries: vec![ids.zulu.clone()],
        });
        let fetcher: Arc<dyn SpotifyEmbedFetcher> = fetcher;
        let (status, _, body) = import_call_with_fetcher(
            &env.state,
            fetcher,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
        let stored = alice_playlists(&env).await;
        assert_eq!(stored.len(), baseline + 1, "only the concurrent playlist was added");
        let concurrent = stored.iter().find(|playlist| playlist.id == "pl-concurrent").expect("concurrent stored");
        assert_eq!(concurrent.entries, vec![ids.zulu.clone()], "the concurrent playlist stays intact");
        assert_eq!(concurrent.revision, 1);
    }

    #[tokio::test]
    async fn spotify_source_save_answers_superseded_when_the_destination_is_replaced_during_fetch() {
        let env = setup_env().await;
        let ids = &env.ids;
        let baseline = alice_playlists(&env).await.len();
        let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
            "First Page",
            "playlist",
            &[("Abbey One", "Alpha Artist", 100_000)],
        ))));
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let playlist_id = body["playlist_id"].as_str().expect("saved playlist id").to_string();

        let fetcher = Arc::new(MutatingEmbedFetcher::new(
            Arc::clone(&env.state),
            spotify_page("Second Page", "playlist", &[("Middle Song", "Solo", 90_000)]),
        ));
        fetcher.arm(FetchMutation::ReplaceWithSuccessor {
            old_id: playlist_id.clone(),
            new_id: "pl-successor".to_string(),
            entries: vec![ids.zulu.clone()],
        });
        env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
        let fetcher: Arc<dyn SpotifyEmbedFetcher> = fetcher;
        let (status, _, body) = import_call_with_fetcher(
            &env.state,
            fetcher,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
        let stored = alice_playlists(&env).await;
        assert_eq!(stored.len(), baseline + 1, "the seeded playlists plus the successor");
        let successor = stored.iter().find(|playlist| playlist.id == "pl-successor").expect("successor stored");
        assert_eq!(successor.entries, vec![ids.zulu.clone()], "the successor entries stay intact");
        assert_eq!(successor.revision, 1);
        assert!(stored.iter().all(|playlist| playlist.id != playlist_id), "the replaced destination stays deleted");
    }

    #[tokio::test]
    async fn spotify_source_save_answers_superseded_when_the_destination_is_deleted_during_fetch() {
        let env = setup_env().await;
        let baseline = alice_playlists(&env).await.len();
        let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
            "First Page",
            "playlist",
            &[("Abbey One", "Alpha Artist", 100_000)],
        ))));
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let playlist_id = body["playlist_id"].as_str().expect("saved playlist id").to_string();

        let fetcher = Arc::new(MutatingEmbedFetcher::new(
            Arc::clone(&env.state),
            spotify_page("Second Page", "playlist", &[("Middle Song", "Solo", 90_000)]),
        ));
        fetcher.arm(FetchMutation::Delete { playlist_id });
        env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
        let fetcher: Arc<dyn SpotifyEmbedFetcher> = fetcher;
        let (status, _, body) = import_call_with_fetcher(
            &env.state,
            fetcher,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
        assert_eq!(alice_playlists(&env).await.len(), baseline, "the deleted destination is not recreated");
    }

    #[tokio::test]
    async fn spotify_named_save_answers_superseded_when_the_destination_is_deleted_during_fetch() {
        let env = setup_env().await;
        let baseline = alice_playlists(&env).await.len();
        let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
            "First Page",
            "playlist",
            &[("Abbey One", "Alpha Artist", 100_000)],
        ))));
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let playlist_id = body["playlist_id"].as_str().expect("saved playlist id").to_string();

        let fetcher = Arc::new(MutatingEmbedFetcher::new(
            Arc::clone(&env.state),
            spotify_page("Second Page", "playlist", &[("Middle Song", "Solo", 90_000)]),
        ));
        fetcher.arm(FetchMutation::Delete { playlist_id: playlist_id.clone() });
        env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
        let fetcher: Arc<dyn SpotifyEmbedFetcher> = fetcher;
        let (status, _, body) = import_call_with_fetcher(
            &env.state,
            fetcher,
            &env.alice,
            serde_json::json!({
                "link": IMPORT_PLAYLIST_LINK,
                "preview": false,
                "destination_playlist_id": playlist_id,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
        assert_eq!(alice_playlists(&env).await.len(), baseline, "the deleted destination is not recreated");
    }

    #[tokio::test]
    async fn spotify_import_album_creates_a_playlist() {
        let env = setup_env().await;
        let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
            "Blue in Green",
            "album",
            &[("Abbey One", "Alpha Artist", 100_000)],
        ))));
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({ "link": "spotify:album:ZYXWVUTSRQPONMLKJIHGFE", "preview": false }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["kind"], "album");
        assert_eq!(body["name"], "Blue in Green");
        let playlist_id = body["playlist_id"].as_str().expect("saved playlist id").to_string();
        assert_eq!(fake.seen_urls(), vec!["https://open.spotify.com/embed/album/ZYXWVUTSRQPONMLKJIHGFE".to_string()]);
        let stored = alice_playlists(&env).await;
        let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("album playlist stored");
        assert_eq!(saved.name, "Blue in Green");
        assert_eq!(saved.entries, vec![env.ids.abbey_one.clone()]);
        assert_eq!(saved.source_url.as_deref(), Some("https://open.spotify.com/album/ZYXWVUTSRQPONMLKJIHGFE"));
    }

    #[tokio::test]
    async fn spotify_import_truncated_flag_passes_through() {
        let env = setup_env().await;
        let mut owned: Vec<(String, String, u64)> =
            vec![("Abbey One".to_string(), "Alpha Artist".to_string(), 100_000)];
        for index in 1..100 {
            owned.push((format!("Filler {index}"), "Nobody".to_string(), 1000));
        }
        let tracks: Vec<(&str, &str, u64)> =
            owned.iter().map(|(title, artist, duration)| (title.as_str(), artist.as_str(), *duration)).collect();
        let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page("Big Mix", "playlist", &tracks))));
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": true }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 100);
        assert_eq!(body["found"], 1);
        assert_eq!(body["truncated"], true);
        assert_eq!(body["missing"].as_array().expect("missing array").len(), 99);
        assert_eq!(body["missing"][0]["index"], 1);
        assert_eq!(body["missing"][98]["index"], 99);
    }

    #[tokio::test]
    async fn rejected_playlist_update_keeps_name_and_private_flag() {
        let env = setup_env().await;
        let ids = &env.ids;
        let hidden = ids.other.clone();
        env.state
            .subsonic_users
            .update("music:alice-id", move |data| {
                data.upsert_playlist(PlaylistData {
                    id: "pl-f1".to_string(),
                    name: "Mine F1".to_string(),
                    comment: None,
                    public: false,
                    created_ms: 1_000,
                    changed_ms: 2_000,
                    entries: vec![hidden; 4_999],
                    source_url: None,
                    order: 99,
                    revision: 0,
                });
                Ok(())
            })
            .await
            .expect("seed playlist");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-f1/ops",
            Some(serde_json::json!({
                "ops": [
                    { "op": "rename", "name": "Renamed" },
                    { "op": "set_public", "public": true },
                    { "op": "append", "track_ids": [ids.abbey_one, ids.zulu] },
                ]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "playlist entry limit of 5000 exceeded" }));
        let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        let playlist = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-f1").expect("playlist");
        assert_eq!(playlist.name, "Mine F1", "a rejected update keeps the old name");
        assert!(!playlist.public, "a rejected update keeps the playlist private");
        assert_eq!(playlist.entries.len(), 4_999, "a rejected update keeps the stored entries");
    }

    #[tokio::test]
    async fn bound_spotify_save_ignores_the_unused_name() {
        let env = setup_env().await;
        let ids = &env.ids;
        let source_url = "https://open.spotify.com/playlist/dest1";
        let first = ids.abbey_one.clone();
        env.state
            .subsonic_users
            .update("music:alice-id", move |data| {
                data.upsert_playlist(PlaylistData {
                    id: "pl-dest".to_string(),
                    name: "Dest Old".to_string(),
                    comment: None,
                    public: false,
                    created_ms: 1_000,
                    changed_ms: 2_000,
                    entries: vec![first],
                    source_url: Some(source_url.to_string()),
                    order: 99,
                    revision: 0,
                });
                Ok(())
            })
            .await
            .expect("seed destination");
        let view = env.state.music_view("main", env.state.music_index.load()).await;
        let access = MusicAccess {
            key: "music:alice-id".to_string(),
            epoch: env.state.subsonic_users.epoch("music:alice-id"),
            view,
        };
        let long_name = "x".repeat(257);
        let entries = vec![ids.zulu.clone()];

        // An unknown or mismatched named destination classifies
        // as a rejection before any fetch, so no save plan exists
        // for it and the unused name never reaches a check.
        let seeded = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(
            spotify_destination_class(&seeded, Some("pl-nope"), None, source_url),
            SpotifyDestinationClass::Reject,
            "an unknown destination id rejects"
        );
        assert_eq!(
            spotify_destination_class(&seeded, Some("pl-nope"), Some(0), source_url),
            SpotifyDestinationClass::Reject,
            "an unknown destination id rejects with a sent revision too"
        );
        assert_eq!(
            spotify_destination_class(&seeded, Some("pl-dest"), None, "https://open.spotify.com/playlist/other1"),
            SpotifyDestinationClass::Reject,
            "a named destination with another source rejects"
        );
        assert_eq!(
            spotify_destination_class(&seeded, Some("pl-dest"), None, source_url),
            SpotifyDestinationClass::Plan(SpotifyDestination::Bound {
                playlist_id: "pl-dest".to_string(),
                revision: 0,
                named: true
            }),
            "a named destination with this source binds at its stored revision"
        );
        assert_eq!(
            spotify_destination_class(&seeded, None, None, source_url),
            SpotifyDestinationClass::Plan(SpotifyDestination::Bound {
                playlist_id: "pl-dest".to_string(),
                revision: 0,
                named: false
            }),
            "the source playlist binds unnamed"
        );
        assert_eq!(
            spotify_destination_class(&seeded, None, None, "https://open.spotify.com/playlist/new1"),
            SpotifyDestinationClass::Plan(SpotifyDestination::Create),
            "an unknown source creates"
        );

        // A matching destination saves without a name check.
        let saved_id = save_spotify_playlist(
            &env.state,
            &access,
            &long_name,
            source_url,
            entries.clone(),
            SpotifyDestination::Bound { playlist_id: "pl-dest".to_string(), revision: 0, named: true },
        )
        .await
        .expect("bound save keeps the destination");
        assert_eq!(saved_id, "pl-dest", "the bound save keeps the destination");
        let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        let saved = snapshot.playlists.iter().find(|playlist| playlist.id == saved_id).expect("saved playlist");
        assert_eq!(saved.name, "Dest Old", "the bound save never uses the submitted name");
        assert_eq!(saved.entries, entries);

        // Creating a playlist still checks the name it uses.
        let result = save_spotify_playlist(
            &env.state,
            &access,
            &long_name,
            "https://open.spotify.com/playlist/new1",
            entries.clone(),
            SpotifyDestination::Create,
        )
        .await;
        let response = result.expect_err("creation checks its name");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = to_bytes(response.into_body(), 100_000).await.expect("error body reads");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("error json");
        assert_eq!(body, serde_json::json!({ "error": "name exceeds 256 characters" }));
    }

    #[tokio::test]
    async fn playlist_detail_without_limit_answers_the_default_page() {
        let env = setup_env().await;
        let track = env.ids.abbey_one.clone();
        env.state
            .subsonic_users
            .update("music:alice-id", move |data| {
                data.upsert_playlist(PlaylistData {
                    id: "pl-p1".to_string(),
                    name: "Paged Sixty".to_string(),
                    comment: None,
                    public: false,
                    created_ms: 1_000,
                    changed_ms: 2_000,
                    entries: vec![track; 60],
                    source_url: None,
                    order: 99,
                    revision: 0,
                });
                Ok(())
            })
            .await
            .expect("seed playlist");
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists/pl-p1").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["song_count"], 60);
        assert_eq!(body["total"], 60, "the envelope total covers the whole playlist");
        assert_eq!(body["items"].as_array().expect("items").len(), 50, "no limit answers the default page");
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists/pl-p1?limit=100").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 60);
        assert_eq!(body["items"].as_array().expect("items").len(), 60);
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists/pl-p1?offset=55&limit=100").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 60);
        assert_eq!(body["items"].as_array().expect("items").len(), 5);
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
                TargetUserDto {
                    target: "empty".to_string(),
                    credentials: vec![music_user("nora", true, Some("nora-id"))],
                },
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

    #[tokio::test]
    async fn playlist_ops_apply_each_edit_and_answer_the_header_only() {
        let env = setup_env().await;
        let ids = &env.ids;
        let seeded =
            vec![ids.abbey_one.clone(), ids.other.clone(), ids.zulu.clone(), ids.other.clone(), ids.middle.clone()];
        let seed_entries = seeded.clone();
        env.state
            .subsonic_users
            .update("music:alice-id", move |data| {
                data.upsert_playlist(PlaylistData {
                    id: "pl-ops".to_string(),
                    name: "Ops".to_string(),
                    comment: None,
                    public: false,
                    created_ms: 1_000,
                    changed_ms: 2_000,
                    entries: seed_entries,
                    source_url: None,
                    order: 90,
                    revision: 0,
                });
                Ok(())
            })
            .await
            .expect("seed playlist");
        let stored = |env: &Env| {
            let state = env.state.clone();
            async move {
                state
                    .subsonic_users
                    .snapshot("music:alice-id")
                    .await
                    .expect("snapshot")
                    .playlists
                    .into_iter()
                    .find(|playlist| playlist.id == "pl-ops")
                    .expect("playlist")
                    .entries
            }
        };
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-ops/ops",
            Some(serde_json::json!({
                "ops": [
                    { "op": "rename", "name": "Ops Renamed" },
                    { "op": "set_public", "public": true },
                    { "op": "set_comment", "comment": "hi" },
                ]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["id"], "pl-ops");
        assert_eq!(body["name"], "Ops Renamed");
        assert_eq!(body["public"], true);
        assert_eq!(body["comment"], "hi");
        assert_eq!(body["owner"], "alice");
        assert_eq!(body["song_count"], 3);
        assert_eq!(body["duration_secs"], 320);
        assert!(body.get("tracks").is_none(), "the ops answer carries no track list: {body}");
        assert!(body.get("items").is_none(), "the ops answer carries no item list: {body}");
        assert!(body["changed_ms"].as_i64().expect("changed") > 2_000, "a landed batch stamps the change");
        assert_eq!(stored(&env).await, seeded);

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-ops/ops",
            Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.alpha] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["song_count"], 4);
        assert_eq!(body["duration_secs"], 440);
        assert!(body.get("tracks").is_none(), "the ops answer carries no track list: {body}");
        assert!(body.get("items").is_none(), "the ops answer carries no item list: {body}");
        let mut with_alpha = seeded.clone();
        with_alpha.push(ids.alpha.clone());
        assert_eq!(stored(&env).await, with_alpha);

        // Visible position 1 is zulu; the hidden entries around it stay.
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-ops/ops",
            Some(serde_json::json!({ "ops": [{ "op": "remove_at", "positions": [1] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["song_count"], 3);
        assert_eq!(body["duration_secs"], 310);
        assert_eq!(
            stored(&env).await,
            vec![ids.abbey_one.clone(), ids.other.clone(), ids.other.clone(), ids.middle.clone(), ids.alpha.clone()]
        );

        // Visible [abbey_one, middle, alpha]; moving alpha to the front
        // lands before abbey_one while leading hidden entries stay put.
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-ops/ops",
            Some(serde_json::json!({ "ops": [{ "op": "move", "from": 2, "to": 0 }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            stored(&env).await,
            vec![ids.alpha.clone(), ids.abbey_one.clone(), ids.other.clone(), ids.other.clone(), ids.middle.clone()]
        );

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-ops/ops",
            Some(serde_json::json!({ "ops": [{ "op": "set_comment", "comment": null }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["comment"].is_null(), "a null comment clears it: {body}");
    }

    #[tokio::test]
    async fn playlist_ops_move_to_the_last_visible_position_keeps_hidden_entries() {
        let env = setup_env().await;
        let ids = &env.ids;
        let entries =
            vec![ids.abbey_one.clone(), ids.other.clone(), ids.zulu.clone(), ids.other.clone(), ids.middle.clone()];
        env.state
            .subsonic_users
            .update("music:alice-id", move |data| {
                data.upsert_playlist(PlaylistData {
                    id: "pl-move".to_string(),
                    name: "Move".to_string(),
                    comment: None,
                    public: false,
                    created_ms: 1_000,
                    changed_ms: 2_000,
                    entries,
                    source_url: None,
                    order: 91,
                    revision: 0,
                });
                Ok(())
            })
            .await
            .expect("seed playlist");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-move/ops",
            Some(serde_json::json!({ "ops": [{ "op": "move", "from": 0, "to": 2 }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["song_count"], 3);
        assert_eq!(body["duration_secs"], 320);
        let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        let playlist = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-move").expect("playlist");
        assert_eq!(
            playlist.entries,
            vec![ids.other.clone(), ids.zulu.clone(), ids.other.clone(), ids.middle.clone(), ids.abbey_one.clone()]
        );
    }

    #[tokio::test]
    async fn playlist_ops_reject_atomically_and_the_old_routes_are_gone() {
        let env = setup_env().await;
        let ids = &env.ids;
        let entries = vec![ids.abbey_one.clone(), ids.zulu.clone()];
        env.state
            .subsonic_users
            .update("music:alice-id", move |data| {
                data.upsert_playlist(PlaylistData {
                    id: "pl-keep".to_string(),
                    name: "Keep".to_string(),
                    comment: None,
                    public: false,
                    created_ms: 1_000,
                    changed_ms: 2_000,
                    entries,
                    source_url: None,
                    order: 92,
                    revision: 0,
                });
                Ok(())
            })
            .await
            .expect("seed playlist");
        let unchanged = |env: &Env| {
            let state = env.state.clone();
            async move {
                let snapshot = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
                let playlist = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-keep").expect("playlist");
                (playlist.name.clone(), playlist.public, playlist.entries.clone())
            }
        };
        let expect_kept = vec![ids.abbey_one.clone(), ids.zulu.clone()];
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-keep/ops",
            Some(serde_json::json!({
                "ops": [
                    { "op": "rename", "name": "Changed" },
                    { "op": "remove_at", "positions": [5] },
                ]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "invalid_position" }));
        assert_eq!(unchanged(&env).await, ("Keep".to_string(), false, expect_kept.clone()));

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-keep/ops",
            Some(serde_json::json!({ "ops": [{ "op": "move", "from": 0, "to": 2 }] })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "invalid_position" }));
        assert_eq!(unchanged(&env).await, ("Keep".to_string(), false, expect_kept.clone()));

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-keep/ops",
            Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.other] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(unchanged(&env).await, ("Keep".to_string(), false, expect_kept.clone()));

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-keep/ops",
            Some(serde_json::json!({ "ops": [{ "op": "rename", "name": " " }] })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "missing_name" }));

        let (status, _) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-nope/ops",
            Some(serde_json::json!({ "ops": [{ "op": "rename", "name": "Nope" }] })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "an unknown playlist answers 404");

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-private/ops",
            Some(serde_json::json!({ "ops": [{ "op": "rename", "name": "Hacked" }] })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "forbidden" }));

        let (status, _) = call_jwt(
            &env.state,
            &env.alice,
            "PUT",
            "/api/v1/me/music/playlists/pl-keep",
            Some(serde_json::json!({ "name": "Old" })),
        )
        .await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "the full-list PUT is gone");
        let (status, _) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-keep/tracks",
            Some(serde_json::json!({ "track_ids": [ids.alpha] })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "the tracks append route is gone");
        assert_eq!(unchanged(&env).await, ("Keep".to_string(), false, expect_kept));
    }

    #[tokio::test]
    async fn playlist_ops_append_source_expands_visible_tracks_only() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-mine/ops",
            Some(
                serde_json::json!({ "ops": [{ "op": "append_source", "source": { "source": "album", "id": ids.zoo_album } }] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["song_count"], 4);
        assert!(body.get("tracks").is_none(), "the ops answer carries no track list: {body}");
        assert!(body.get("items").is_none(), "the ops answer carries no item list: {body}");
        let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        let playlist = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-mine").expect("playlist");
        let expected =
            vec![ids.abbey_one.clone(), ids.other.clone(), ids.zulu.clone(), ids.alpha.clone(), ids.zulu.clone()];
        assert_eq!(playlist.entries, expected);

        let (status, _) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-mine/ops",
            Some(
                serde_json::json!({ "ops": [{ "op": "append_source", "source": { "source": "album", "id": "al-nope" } }] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "an unknown source answers 404");
        let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        let playlist = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-mine").expect("playlist");
        assert_eq!(playlist.entries, expected, "a rejected source append stored nothing");
    }

    #[tokio::test]
    async fn queue_artist_source_appends_unplayed_album_tracks_after_top_tracks() {
        let env = setup_env().await;
        let ids = &env.ids;
        // Alice played abbey_one (count 5) but never abbey_two, so the
        // artist source keeps the top track first and appends the rest
        // of the Abbey album in album order.
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({
                "position_version": 0,
                "ops": [{ "op": "play_source", "source": { "source": "artist", "id": ids.alpha_artist } }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 1, "created_entry_ids": [1, 2], "position_version": 1 }));
        let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        let queued: Vec<String> = snapshot.play_queue.entries.iter().map(|entry| entry.track_id.clone()).collect();
        assert_eq!(queued, vec![ids.abbey_one.clone(), ids.abbey_two.clone()]);

        // Mallory never played the only track of the other artist, so
        // the source still expands instead of answering 404.
        let (status, body) = call_jwt(
            &env.state,
            &env.mallory,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({
                "position_version": 0,
                "ops": [{ "op": "play_source", "source": { "source": "artist", "id": ids.other_artist } }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 1, "created_entry_ids": [1], "position_version": 1 }));
        let snapshot = env.state.subsonic_users.snapshot("music:mallory-id").await.expect("snapshot");
        let queued: Vec<String> = snapshot.play_queue.entries.iter().map(|entry| entry.track_id.clone()).collect();
        assert_eq!(queued, vec![ids.other.clone()]);
    }

    #[tokio::test]
    async fn queue_play_source_expands_visible_tracks_without_the_browser() {
        let env = setup_env().await;
        let ids = &env.ids;
        let queue_tracks = |env: &Env| {
            let state = env.state.clone();
            async move {
                let snapshot = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
                (
                    snapshot.play_queue.entries.iter().map(|entry| entry.track_id.clone()).collect::<Vec<String>>(),
                    snapshot.play_queue.current_entry_id,
                    snapshot.play_queue.revision,
                )
            }
        };
        let play_source = |env: &Env, position_version: u64, source: serde_json::Value| {
            let state = env.state.clone();
            let token = env.alice.clone();
            async move {
                call_jwt(
                    &state,
                    &token,
                    "POST",
                    "/api/v1/me/music/queue/ops",
                    Some(serde_json::json!({ "position_version": position_version, "ops": [{ "op": "play_source", "source": source }] })),
                )
                .await
            }
        };

        // pl-mine holds [abbey_one, other (hidden for alice), zulu].
        let (status, body) = play_source(&env, 0, serde_json::json!({ "source": "playlist", "id": "pl-mine" })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 1, "created_entry_ids": [1, 2], "position_version": 1 }));
        assert_eq!(
            queue_tracks(&env).await,
            (vec![ids.abbey_one.clone(), ids.zulu.clone()], Some(1), 1),
            "hidden tracks never enter the played queue"
        );

        let (status, body) =
            play_source(&env, 1, serde_json::json!({ "source": "album", "id": ids.abbey_album, "start_index": 1 }))
                .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 2, "created_entry_ids": [3, 4], "position_version": 2 }));
        assert_eq!(
            queue_tracks(&env).await,
            (vec![ids.abbey_one.clone(), ids.abbey_two.clone()], Some(4), 2),
            "the start track becomes current"
        );

        // Seed 42 shuffles [abbey_one, zulu] to [zulu, abbey_one].
        let (status, body) =
            play_source(&env, 2, serde_json::json!({ "source": "playlist", "id": "pl-mine", "shuffle_seed": 42 }))
                .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 3, "created_entry_ids": [5, 6], "position_version": 3 }));
        assert_eq!(
            queue_tracks(&env).await,
            (vec![ids.zulu.clone(), ids.abbey_one.clone()], Some(5), 3),
            "the seed fixes the shuffled order"
        );

        // Beta Band top tracks by play count: alpha (4) before zulu (2).
        let (status, body) =
            play_source(&env, 3, serde_json::json!({ "source": "artist", "id": ids.beta_artist })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            queue_tracks(&env).await,
            (vec![ids.alpha.clone(), ids.zulu.clone()], Some(7), 4),
            "an artist source plays its top tracks"
        );

        let (status, body) = play_source(&env, 4, serde_json::json!({ "source": "genre", "id": "Rock" })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            queue_tracks(&env).await,
            (vec![ids.alpha.clone(), ids.zulu.clone()], Some(9), 5),
            "a genre source plays its songs by title"
        );

        // Mallory public playlist holds [other (hidden), abbey_one].
        let (status, body) = play_source(&env, 5, serde_json::json!({ "source": "playlist", "id": "pl-public" })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 6, "created_entry_ids": [11], "position_version": 6 }));
        assert_eq!(
            queue_tracks(&env).await,
            (vec![ids.abbey_one.clone()], Some(11), 6),
            "a public playlist plays its visible tracks only"
        );
    }

    #[tokio::test]
    async fn queue_sources_reject_unknown_empty_and_out_of_range_sources() {
        let env = setup_env().await;
        let ids = &env.ids;
        let hidden = ids.other.clone();
        env.state
            .subsonic_users
            .update("music:alice-id", move |data| {
                data.upsert_playlist(PlaylistData {
                    id: "pl-empty".to_string(),
                    name: "Empty Visible".to_string(),
                    comment: None,
                    public: false,
                    created_ms: 1_000,
                    changed_ms: 2_000,
                    entries: vec![hidden.clone(), hidden],
                    source_url: None,
                    order: 93,
                    revision: 0,
                });
                Ok(())
            })
            .await
            .expect("seed empty playlist");
        let cases: Vec<(serde_json::Value, StatusCode, Option<&str>)> = vec![
            (serde_json::json!({ "source": "playlist", "id": "pl-nope" }), StatusCode::NOT_FOUND, None),
            (serde_json::json!({ "source": "playlist", "id": "pl-empty" }), StatusCode::NOT_FOUND, None),
            (serde_json::json!({ "source": "album", "id": "al-nope" }), StatusCode::NOT_FOUND, None),
            (serde_json::json!({ "source": "genre", "id": "Nope" }), StatusCode::NOT_FOUND, None),
            (
                serde_json::json!({ "source": "album", "id": ids.abbey_album, "start_index": 2 }),
                StatusCode::BAD_REQUEST,
                Some("invalid_start_index"),
            ),
            (serde_json::json!({ "source": "bogus", "id": "x" }), StatusCode::BAD_REQUEST, Some("invalid_source")),
        ];
        for (source, expected_status, expected_error) in cases {
            let (status, body) = call_jwt(
                &env.state,
                &env.alice,
                "POST",
                "/api/v1/me/music/queue/ops",
                Some(serde_json::json!({ "ops": [{ "op": "play_source", "source": source }] })),
            )
            .await;
            assert_eq!(status, expected_status, "{body}");
            if let Some(error) = expected_error {
                assert_eq!(body, serde_json::json!({ "error": error }));
            }
            let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
            assert_eq!(snapshot.play_queue.entries.len(), 0, "a rejected source stores nothing");
            assert_eq!(snapshot.play_queue.revision, 0, "a rejected source keeps the revision");
        }
    }

    #[tokio::test]
    async fn queue_append_source_appends_shuffled_and_stops_at_the_limit() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(
                serde_json::json!({ "ops": [{ "op": "append_source", "source": { "source": "album", "id": ids.zoo_album } }] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 1, "created_entry_ids": [1, 2], "position_version": 0 }));
        // Seed 42 shuffles [alpha, zulu] to [zulu, alpha].
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({
                "ops": [{
                    "op": "append_source",
                    "source": { "source": "album", "id": ids.zoo_album, "shuffle_seed": 42 },
                }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 2, "created_entry_ids": [3, 4], "position_version": 0 }));
        let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        let queued: Vec<String> = snapshot.play_queue.entries.iter().map(|entry| entry.track_id.clone()).collect();
        assert_eq!(
            queued,
            vec![ids.alpha.clone(), ids.zulu.clone(), ids.zulu.clone(), ids.alpha.clone()],
            "the appended source lands shuffled"
        );

        // A queue one below the cap takes only the first source track.
        let env = setup_env().await;
        let ids = &env.ids;
        let filler = vec![ids.abbey_one.clone(); 4_999];
        env.state
            .subsonic_users
            .update("music:alice-id", move |data| {
                let mut queue = data.play_queue.clone();
                queue.insert_at(0, &filler);
                data.replace_queue(queue);
                Ok(())
            })
            .await
            .expect("seed queue");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(
                serde_json::json!({ "ops": [{ "op": "append_source", "source": { "source": "album", "id": ids.zoo_album } }] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["created_entry_ids"].as_array().expect("created").len(), 1, "only the room left appends");
        let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(snapshot.play_queue.entries.len(), 5_000);
        assert_eq!(
            snapshot.play_queue.entries.last().expect("last entry").track_id,
            ids.alpha,
            "the expansion stops at the limit in source order"
        );
    }

    #[tokio::test]
    async fn queue_play_source_caps_at_the_queue_limit() {
        let env = setup_env().await;
        let ids = &env.ids;
        let big = ids.abbey_one.clone();
        env.state
            .subsonic_users
            .update("music:alice-id", move |data| {
                data.upsert_playlist(PlaylistData {
                    id: "pl-big".to_string(),
                    name: "Big".to_string(),
                    comment: None,
                    public: false,
                    created_ms: 1_000,
                    changed_ms: 2_000,
                    entries: vec![big; 6_000],
                    source_url: None,
                    order: 94,
                    revision: 0,
                });
                Ok(())
            })
            .await
            .expect("seed big playlist");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(
                serde_json::json!({ "position_version": 0, "ops": [{ "op": "play_source", "source": { "source": "playlist", "id": "pl-big" } }] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["revision"], 1);
        assert_eq!(body["created_entry_ids"].as_array().expect("created").len(), 5_000);
        let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(snapshot.play_queue.entries.len(), 5_000, "the played queue caps at the limit");
        assert_eq!(snapshot.play_queue.current_entry_id, Some(1));
        assert!(
            snapshot.play_queue.entries.iter().all(|entry| entry.track_id == ids.abbey_one),
            "every capped entry is the seeded track"
        );
    }

    #[tokio::test]
    async fn playlist_detail_answers_total_and_items_page() {
        let env = setup_env().await;
        // pl-mine holds [abbey_one, other (hidden), zulu]: two visible tracks.
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists/pl-mine?offset=0&limit=1").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["id"], "pl-mine");
        assert_eq!(body["total"], 2, "the detail envelope carries the visible total: {body}");
        assert_eq!(body["items"].as_array().expect("items array").len(), 1, "one page item: {body}");
        assert_eq!(body["items"][0]["id"], env.ids.abbey_one);
        assert!(body.get("tracks").is_none(), "the detail envelope has no tracks key: {body}");
        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists/pl-mine?offset=1&limit=50").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 2);
        assert_eq!(body["items"][0]["id"], env.ids.zulu);
    }

    #[tokio::test]
    async fn playlist_ops_reject_a_stale_revision_and_edit_duplicates_by_position() {
        let env = setup_env().await;
        let ids = &env.ids;
        env.state
            .subsonic_users
            .update("music:alice-id", |data| {
                let playlist = data.playlists.iter_mut().find(|playlist| playlist.id == "pl-mine").expect("pl-mine");
                playlist.entries = vec![ids.abbey_one.clone(), ids.abbey_one.clone(), ids.zulu.clone()];
                data.touch_playlist("pl-mine");
                Ok(())
            })
            .await
            .expect("seed duplicates");
        let (status, detail) = get(&env.state, &env.alice, "/api/v1/me/music/playlists/pl-mine").await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        let revision = detail["revision"].as_u64().expect("detail carries the playlist revision");

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-mine/ops",
            Some(serde_json::json!({ "revision": revision + 99, "ops": [{ "op": "remove_at", "positions": [0] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
        let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        let playlist = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-mine").expect("playlist");
        assert_eq!(
            playlist.entries,
            vec![ids.abbey_one.clone(), ids.abbey_one.clone(), ids.zulu.clone()],
            "a stale revision applies nothing"
        );

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-mine/ops",
            Some(serde_json::json!({ "revision": revision, "ops": [{ "op": "remove_at", "positions": [1] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["revision"], revision + 1, "the answer carries the bumped revision: {body}");
        let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        let playlist = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-mine").expect("playlist");
        assert_eq!(
            playlist.entries,
            vec![ids.abbey_one.clone(), ids.zulu.clone()],
            "only the second duplicate occurrence went"
        );

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-mine/ops",
            Some(serde_json::json!({ "revision": revision, "ops": [{ "op": "remove_at", "positions": [0] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
    }

    #[tokio::test]
    async fn playlist_append_source_over_the_cap_is_rejected() {
        let env = setup_env().await;
        let ids = &env.ids;
        env.state
            .subsonic_users
            .update("music:alice-id", |data| {
                let order = data.next_playlist_order;
                data.next_playlist_order = data.next_playlist_order.saturating_add(2);
                data.upsert_playlist(PlaylistData {
                    id: "pl-source-big".to_string(),
                    name: "Source Big".to_string(),
                    comment: None,
                    public: false,
                    created_ms: 1,
                    changed_ms: 1,
                    entries: vec![ids.abbey_one.clone(); MAX_PLAYLIST_ENTRIES + 1],
                    source_url: None,
                    order,
                    revision: 0,
                });
                data.upsert_playlist(PlaylistData {
                    id: "pl-target".to_string(),
                    name: "Target".to_string(),
                    comment: None,
                    public: false,
                    created_ms: 1,
                    changed_ms: 1,
                    entries: Vec::new(),
                    source_url: None,
                    order: order + 1,
                    revision: 0,
                });
                Ok(())
            })
            .await
            .expect("seed playlists");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-target/ops",
            Some(serde_json::json!({
                "ops": [{ "op": "append_source", "source": { "source": "playlist", "id": "pl-source-big" } }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "limit" }), "an over-cap source answers the limit error");
        let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        let target = snapshot.playlists.iter().find(|playlist| playlist.id == "pl-target").expect("target");
        assert!(target.entries.is_empty(), "nothing was appended: {:?}", target.entries.len());
    }

    #[tokio::test]
    async fn queue_play_source_validates_start_index_against_the_capped_list() {
        let env = setup_env().await;
        let ids = &env.ids;
        env.state
            .subsonic_users
            .update("music:alice-id", |data| {
                let order = data.next_playlist_order;
                data.next_playlist_order = data.next_playlist_order.saturating_add(1);
                data.upsert_playlist(PlaylistData {
                    id: "pl-huge".to_string(),
                    name: "Huge".to_string(),
                    comment: None,
                    public: false,
                    created_ms: 1,
                    changed_ms: 1,
                    entries: vec![ids.abbey_one.clone(); MAX_PLAY_QUEUE_ENTRIES + 1],
                    source_url: None,
                    order,
                    revision: 0,
                });
                Ok(())
            })
            .await
            .expect("seed huge playlist");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({
                "ops": [{ "op": "play_source", "source": { "source": "playlist", "id": "pl-huge", "start_index": MAX_PLAY_QUEUE_ENTRIES } }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "invalid_start_index" }));
        let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert!(snapshot.play_queue.entries.is_empty(), "the rejected play stored nothing");

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({
                "position_version": 0, "ops": [{ "op": "play_source", "source": { "source": "playlist", "id": "pl-huge", "start_index": MAX_PLAY_QUEUE_ENTRIES - 1 } }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(snapshot.play_queue.entries.len(), MAX_PLAY_QUEUE_ENTRIES);
        assert_eq!(snapshot.play_queue.current_entry_id, Some(MAX_PLAY_QUEUE_ENTRIES as u64));
    }

    #[tokio::test]
    async fn queue_source_append_truncates_against_the_working_queue() {
        let env = setup_env().await;
        let ids = &env.ids;
        seed_queue(&env, queue_of(&vec![ids.alpha.clone(); MAX_PLAY_QUEUE_ENTRIES], Some(1), 0, 7)).await;
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "position_version": 0, "ops": [
                { "op": "remove", "entry_ids": [1] },
                { "op": "append_source", "source": { "source": "album", "id": ids.abbey_album } }
            ] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["created_entry_ids"].as_array().expect("created ids").len(),
            1,
            "one source track fits the freed slot: {body}"
        );
        let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(data.play_queue.entries.len(), MAX_PLAY_QUEUE_ENTRIES);
        assert_eq!(
            data.play_queue.entries.last().expect("last entry").track_id,
            ids.abbey_one,
            "the first album track took the freed slot"
        );

        seed_queue(&env, queue_of(&vec![ids.alpha.clone(); MAX_PLAY_QUEUE_ENTRIES - 1], None, 0, 3)).await;
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [
                { "op": "append_source", "source": { "source": "album", "id": ids.abbey_album } },
                { "op": "append_source", "source": { "source": "album", "id": ids.abbey_album } }
            ] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["created_entry_ids"].as_array().expect("created ids").len(), 1, "{body}");
        let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(data.play_queue.entries.len(), MAX_PLAY_QUEUE_ENTRIES);
    }

    #[tokio::test]
    async fn queue_position_version_guards_position_writes() {
        let env = setup_env().await;
        let ids = &env.ids;
        seed_queue(&env, queue_of(&[ids.alpha.clone(), ids.zulu.clone()], Some(1), 100, 3)).await;

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "PUT",
            "/api/v1/me/music/queue/position",
            Some(serde_json::json!({ "revision": 3, "entry_id": 2, "position_ms": 5000, "position_version": 7 })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body,
            serde_json::json!({ "error": "position_superseded", "position_version": 0 }),
            "the conflict carries the stored position version"
        );

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "PUT",
            "/api/v1/me/music/queue/position",
            Some(serde_json::json!({ "revision": 3, "entry_id": 2, "position_ms": 5000, "position_version": 0 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            serde_json::json!({ "revision": 3, "entry_id": 2, "position_ms": 5000, "position_version": 1 })
        );

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "PUT",
            "/api/v1/me/music/queue/position",
            Some(serde_json::json!({ "revision": 3, "entry_id": 2, "position_ms": 9000, "position_version": 0 })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body,
            serde_json::json!({ "error": "position_superseded", "position_version": 1 }),
            "the conflict carries the version the earlier write bumped to"
        );
        let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(data.play_queue.position_ms, 5000, "the delayed older save stored nothing");

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "PUT",
            "/api/v1/me/music/queue/position",
            Some(serde_json::json!({ "revision": 3, "entry_id": 2, "position_ms": 9000, "position_version": 1 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["position_version"], 2);

        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/queue?offset=0&limit=10").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["position_version"], 2, "the queue page carries the current position version: {body}");

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.middle] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["position_version"], 2, "content ops return the current position version: {body}");
    }

    #[tokio::test]
    async fn queue_ops_current_writers_require_the_position_version() {
        let env = setup_env().await;
        let ids = &env.ids;
        seed_queue(&env, queue_of(&[ids.alpha.clone(), ids.zulu.clone()], Some(1), 100, 3)).await;

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "revision": 3, "ops": [{ "op": "set_current", "entry_id": 2, "position_ms": 7000 }] })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "a set_current without the position version is rejected: {body}");
        assert_eq!(body, serde_json::json!({ "error": "position_superseded", "position_version": 0 }));
        let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(data.play_queue.current_entry_id, Some(1), "the rejected set_current stored nothing");
        assert_eq!(data.play_queue.position_ms, 100);
        assert_eq!(data.play_queue.revision, 3);

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({
                "revision": 3, "position_version": 7,
                "ops": [{ "op": "set_current", "entry_id": 2, "position_ms": 7000 }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "a stale position version is rejected: {body}");
        assert_eq!(body, serde_json::json!({ "error": "position_superseded", "position_version": 0 }));

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({
                "revision": 3, "position_version": 0,
                "ops": [{ "op": "set_current", "entry_id": 2, "position_ms": 7000 }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 4, "created_entry_ids": [], "position_version": 1 }));

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [{ "op": "play", "track_ids": [ids.alpha], "start_index": 0 }] })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "a delayed play without the current version is rejected: {body}");
        assert_eq!(body, serde_json::json!({ "error": "position_superseded", "position_version": 1 }));
        let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(data.play_queue.entries.len(), 2, "the rejected play stored nothing");
        assert_eq!(data.play_queue.current_entry_id, Some(2));

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(
                serde_json::json!({ "position_version": 1, "ops": [{ "op": "play", "track_ids": [ids.alpha], "start_index": 0 }] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "revision": 5, "created_entry_ids": [3], "position_version": 2 }));

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.middle] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "a content-only batch needs no position version: {body}");
        assert_eq!(body["position_version"], 2, "content ops do not bump the position version: {body}");

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [{ "op": "remove", "entry_ids": [3] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "removing the current entry without the version is rejected: {body}");
        assert_eq!(body, serde_json::json!({ "error": "position_superseded", "position_version": 2 }));

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "position_version": 2, "ops": [{ "op": "remove", "entry_ids": [3] }] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["position_version"], 3, "removing the current entry bumps the position version: {body}");
        let data = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(data.play_queue.current_entry_id, Some(4), "the fallback entry becomes current");
    }

    #[tokio::test]
    async fn playlist_create_with_source_lands_in_one_op() {
        let env = setup_env().await;
        let ids = &env.ids;
        let before = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot").playlists.len();
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists",
            Some(serde_json::json!({
                "name": "From Album",
                "source": { "source": "album", "id": ids.abbey_album }
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["song_count"], 2, "the created playlist holds the album tracks: {body}");
        assert!(body.get("items").is_none(), "the create answer carries no track page: {body}");
        let created_id = body["id"].as_str().expect("created playlist id").to_string();
        let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        let created = snapshot.playlists.iter().find(|playlist| playlist.id == created_id).expect("created playlist");
        assert_eq!(created.entries, vec![ids.abbey_one.clone(), ids.abbey_two.clone()]);

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists",
            Some(serde_json::json!({
                "name": "From Nowhere",
                "source": { "source": "album", "id": "no-such-album" }
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot").playlists.len();
        assert_eq!(after, before + 1, "the failed create left no orphan playlist");
    }

    #[tokio::test]
    async fn queue_ops_batch_over_the_op_limit_answers_limit_and_stores_nothing() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (_, before) = get(&env.state, &env.alice, "/api/v1/me/music/queue").await;
        let ops: Vec<serde_json::Value> =
            (0..65).map(|_| serde_json::json!({ "op": "append", "track_ids": [ids.alpha] })).collect();
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": ops })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "limit" }));
        let (_, after) = get(&env.state, &env.alice, "/api/v1/me/music/queue").await;
        assert_eq!(after["total"], before["total"], "the rejected batch stored nothing");
    }

    #[tokio::test]
    async fn queue_ops_retained_expansions_are_bounded_and_a_remove_frees_room() {
        let env = setup_env().await;
        let ids = &env.ids;
        let big = ids.alpha.clone();
        env.state
            .subsonic_users
            .update("music:alice-id", move |data| {
                for (index, id) in ["pl-big-1", "pl-big-2", "pl-big-3"].iter().enumerate() {
                    data.upsert_playlist(PlaylistData {
                        id: id.to_string(),
                        name: "Big".to_string(),
                        comment: None,
                        public: false,
                        created_ms: 1_000,
                        changed_ms: 2_000,
                        entries: vec![big.clone(); MAX_PLAY_QUEUE_ENTRIES],
                        source_url: None,
                        order: 90 + index as u64,
                        revision: 0,
                    });
                }
                Ok(())
            })
            .await
            .expect("seed big playlists");
        let source_op =
            |id: &str| serde_json::json!({ "op": "append_source", "source": { "source": "playlist", "id": id } });

        // The same source twice shares one expansion: 5000 retained
        // ids fit the bound and the second append finds no room.
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [source_op("pl-big-1"), source_op("pl-big-1")] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["created_entry_ids"].as_array().expect("created").len(), MAX_PLAY_QUEUE_ENTRIES);

        // Three distinct 5000-id expansions retain 15000 ids and
        // answer limit before anything applies.
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "ops": [source_op("pl-big-1"), source_op("pl-big-2"), source_op("pl-big-3")] })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "limit" }));
        let (_, queue) = get(&env.state, &env.alice, "/api/v1/me/music/queue").await;
        assert_eq!(queue["total"], MAX_PLAY_QUEUE_ENTRIES, "the rejected batch stored nothing");

        // A clear earlier in the batch frees the room a later
        // append source then fills.
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/queue/ops",
            Some(serde_json::json!({ "position_version": 0, "ops": [{ "op": "clear" }, source_op("pl-big-2")] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["created_entry_ids"].as_array().expect("created").len(), MAX_PLAY_QUEUE_ENTRIES);
    }

    #[tokio::test]
    async fn web_scrobble_without_a_now_playing_report_counts_no_play() {
        let env = setup_env().await;
        let ids = &env.ids;
        let before = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        let recent_before = before.recent_plays.len();
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
            Some(serde_json::json!({ "time_ms": 5000 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "a dropped report still answers ok");
        assert_eq!(body, serde_json::json!({ "recorded": false }), "a dropped report answers recorded false");
        let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(after.recent_plays.len(), recent_before, "no now-playing evidence, no counted play");
        assert_eq!(
            after.plays.get(&ids.alpha).map(|stat| stat.count),
            before.plays.get(&ids.alpha).map(|stat| stat.count)
        );

        let (status, _) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
            Some(serde_json::json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
            Some(serde_json::json!({ "time_ms": 6000 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({ "recorded": true }), "the evidenced scrobble answers recorded true");
        let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(after.recent_plays.len(), recent_before + 1, "the evidenced scrobble counts");
    }

    #[tokio::test]
    async fn web_reports_over_the_minute_bound_are_dropped() {
        let env = setup_env().await;
        let ids = &env.ids;
        for _ in 0..60 {
            let (status, _) = call_jwt(
                &env.state,
                &env.alice,
                "POST",
                &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
                Some(serde_json::json!({})),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }
        let before = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
            Some(serde_json::json!({ "time_ms": 7000 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "a rate-dropped report still answers ok");
        assert_eq!(body, serde_json::json!({ "recorded": false }), "a rate-dropped report answers recorded false");
        let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(after.recent_plays.len(), before.recent_plays.len(), "the 61st report in a minute counts no play");
    }

    #[tokio::test]
    async fn web_playback_attempts_stay_bound_per_tab() {
        let env = setup_env().await;
        let ids = &env.ids;
        let before = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        let recent_before = before.recent_plays.len();
        let (status, body_a) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
            Some(serde_json::json!({ "playback_id": "tab-a" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body_a}");
        assert_eq!(body_a["playback_id"], "tab-a");
        let (status, body_b) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/now-playing/{}", ids.zulu),
            Some(serde_json::json!({ "playback_id": "tab-b" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body_b}");
        assert_eq!(body_b["playback_id"], "tab-b");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
            Some(serde_json::json!({ "time_ms": 9000, "playback_id": "tab-a" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({ "recorded": true }), "the owning tab submission answers recorded true");
        let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(after.recent_plays.len(), recent_before + 1, "tab A submission counts after tab B started");
        assert_eq!(
            after.plays.get(&ids.alpha).map(|stat| stat.count),
            Some(before.plays.get(&ids.alpha).map_or(1, |stat| stat.count + 1))
        );
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
            Some(serde_json::json!({ "time_ms": 9100, "playback_id": "tab-b" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({ "recorded": false }), "another tab attempt answers recorded false");
        let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(
            after.recent_plays.len(),
            recent_before + 1,
            "a submission naming another tab attempt counts nothing"
        );
    }

    #[tokio::test]
    async fn web_now_playing_keeps_an_unnamed_rest_row_of_the_same_user() {
        let env = setup_env().await;
        let ids = &env.ids;
        let key = "music:alice-id";
        let epoch = env.state.subsonic_users.epoch(key);
        let now = now_ms();
        let rest_seq = env.state.subsonic_users.set_now_playing(crate::api::model::NowPlayingEntry {
            key: key.to_string(),
            username: "alice".to_string(),
            track_id: ids.alpha.clone(),
            client: String::new(),
            from_web: false,
            player_id: 0,
            started_ms: now,
            expires_at_ms: now + 600_000,
            epoch,
            report_seq: 0,
        });
        assert_ne!(rest_seq, 0, "the unnamed REST row is accepted");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/now-playing/{}", ids.zulu),
            Some(serde_json::json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let entries: Vec<(String, String)> = env
            .state
            .subsonic_users
            .now_playing_entries()
            .into_iter()
            .filter(|entry| entry.key == key)
            .map(|entry| (entry.client, entry.track_id))
            .collect();
        assert_eq!(
            entries,
            vec![(String::new(), ids.alpha.clone()), ("tuliprox-web".to_string(), ids.zulu.clone()),],
            "a Web start keeps its own row and does not replace the unnamed REST row"
        );
    }

    #[tokio::test]
    async fn web_now_playing_keeps_a_rest_row_named_like_the_web_client() {
        let env = setup_env().await;
        let ids = &env.ids;
        let key = "music:alice-id";
        let epoch = env.state.subsonic_users.epoch(key);
        let now = now_ms();
        let rest_seq = env.state.subsonic_users.set_now_playing(crate::api::model::NowPlayingEntry {
            key: key.to_string(),
            username: "alice".to_string(),
            track_id: ids.alpha.clone(),
            client: "tuliprox-web".to_string(),
            from_web: false,
            player_id: 0,
            started_ms: now,
            expires_at_ms: now + 600_000,
            epoch,
            report_seq: 0,
        });
        assert_ne!(rest_seq, 0, "the REST row named like the Web client is accepted");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/now-playing/{}", ids.zulu),
            Some(serde_json::json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let entries: Vec<(String, String)> = env
            .state
            .subsonic_users
            .now_playing_entries()
            .into_iter()
            .filter(|entry| entry.key == key)
            .map(|entry| (entry.client, entry.track_id))
            .collect();
        assert_eq!(
            entries,
            vec![("tuliprox-web".to_string(), ids.alpha.clone()), ("tuliprox-web".to_string(), ids.zulu.clone()),],
            "a Web start keeps its own row beside a REST row with the same client name"
        );
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
            Some(serde_json::json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let entries: Vec<(String, String)> = env
            .state
            .subsonic_users
            .now_playing_entries()
            .into_iter()
            .filter(|entry| entry.key == key)
            .map(|entry| (entry.client, entry.track_id))
            .collect();
        assert_eq!(
            entries,
            vec![("tuliprox-web".to_string(), ids.alpha.clone()), ("tuliprox-web".to_string(), ids.alpha.clone()),],
            "a second Web start replaces only the Web row and keeps the REST row"
        );
    }

    /// Records every forwarded scrobble event, so tests can count
    /// the provider reports one Web submission enqueues.
    struct RecordingScrobbleHook {
        events: Arc<std::sync::Mutex<Vec<crate::api::model::ScrobbleEvent>>>,
    }

    impl crate::api::model::ScrobbleHook for RecordingScrobbleHook {
        fn on_scrobble(&self, event: &crate::api::model::ScrobbleEvent) {
            self.events.lock().expect("hook lock").push(event.clone());
        }
    }

    #[tokio::test]
    async fn web_scrobble_retry_with_the_same_playback_id_records_once() {
        let env = setup_env().await;
        let ids = &env.ids;
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        env.state
            .subsonic_users
            .set_scrobble_hook(Some(Arc::new(RecordingScrobbleHook { events: Arc::clone(&events) })));
        let before = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        let recent_before = before.recent_plays.len();
        let alpha_before = before.plays.get(&ids.alpha).map_or(0, |stat| stat.count);

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
            Some(serde_json::json!({ "playback_id": "retry-1" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["playback_id"], "retry-1");

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
            Some(serde_json::json!({ "time_ms": 9000, "playback_id": "retry-1" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({ "recorded": true }), "the first submission records");

        // A retry after a lost response names the same attempt: it
        // answers recorded true again without counting or
        // forwarding a second play.
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
            Some(serde_json::json!({ "time_ms": 9100, "playback_id": "retry-1" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({ "recorded": true }), "the retry answers recorded true");

        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/scrobble/{}", ids.zulu),
            Some(serde_json::json!({ "time_ms": 9200, "playback_id": "retry-1" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({ "recorded": false }), "the consumed attempt binds to its track");

        let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(after.recent_plays.len(), recent_before + 1, "two submissions count one play");
        assert_eq!(after.plays.get(&ids.alpha).map_or(0, |stat| stat.count), alpha_before + 1);
        // The now-playing note also forwards once (submission
        // false); the submission forwards must number exactly one.
        let recorded = events.lock().expect("hook lock").clone();
        let submissions: Vec<_> = recorded.iter().filter(|event| event.submission).collect();
        assert_eq!(submissions.len(), 1, "the retry enqueues no second provider report: {recorded:?}");
        assert_eq!(submissions[0].track_id, ids.alpha);
        assert_eq!(submissions[0].played_at_ms, 9000);
    }

    #[tokio::test]
    async fn web_scrobble_retry_after_evidence_expiry_stays_recorded() {
        let env = setup_env().await;
        let ids = &env.ids;
        let before = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        let alpha_before = before.plays.get(&ids.alpha).map_or(0, |stat| stat.count);
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
            Some(serde_json::json!({ "playback_id": "expire-1" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
            Some(serde_json::json!({ "time_ms": 9000, "playback_id": "expire-1" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({ "recorded": true }), "the first submission records");
        // Expire the live evidence: a retry after the window still
        // answers recorded and counts nothing again, because the
        // playback id landed with the recorded play.
        env.state.subsonic_users.register_web_playback(
            "music:alice-id",
            &ids.alpha,
            Some("expire-1"),
            Some(0),
            now_ms() - 120_000,
        );
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
            Some(serde_json::json!({ "time_ms": 9100, "playback_id": "expire-1" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({ "recorded": true }), "the expired-evidence retry stays recorded");
        let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(after.plays.get(&ids.alpha).map_or(0, |stat| stat.count), alpha_before + 1, "one play counted");
    }

    #[tokio::test]
    async fn playback_refresh_renews_evidence_without_publishing_now_playing() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
            Some(serde_json::json!({ "playback_id": "refresh-1" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/now-playing/{}", ids.zulu),
            Some(serde_json::json!({ "playback_id": "refresh-2" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playback/refresh",
            Some(serde_json::json!({ "playback_id": "refresh-1", "track_id": ids.alpha })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "playback_id": "refresh-1" }), "the refresh confirms its attempt");
        let entries = env.state.subsonic_users.now_playing_entries();
        assert_eq!(entries.len(), 1, "the refresh publishes no now playing row: {entries:?}");
        assert_eq!(entries[0].track_id, ids.zulu, "the current track stays now playing");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
            Some(serde_json::json!({ "time_ms": 9000, "playback_id": "refresh-1" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({ "recorded": true }), "the refreshed attempt still submits");
    }

    #[tokio::test]
    async fn live_playback_id_stays_bound_to_its_track() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
            Some(serde_json::json!({ "playback_id": "bind-1" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["playback_id"], "bind-1");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/now-playing/{}", ids.zulu),
            Some(serde_json::json!({ "playback_id": "bind-1" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({}), "re-registering a live id for another track is rejected");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
            Some(serde_json::json!({ "time_ms": 9000, "playback_id": "bind-1" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({ "recorded": true }), "the original track still submits");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            &format!("/api/v1/me/music/scrobble/{}", ids.zulu),
            Some(serde_json::json!({ "time_ms": 9200, "playback_id": "bind-1" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({ "recorded": false }), "the id never binds the other track");
    }

    #[tokio::test]
    async fn dropped_scrobble_submission_releases_its_claim() {
        let env = setup_env().await;
        let ids = &env.ids;
        write_catalog(&env.state, "empty", std::slice::from_ref(&ids.alpha));
        env.state.subsonic_users.register_web_playback(
            "music:nora-id",
            &ids.alpha,
            Some("drop-1"),
            Some(100),
            now_ms(),
        );
        // Warm the state load, then park the first submission
        // between its claim and its commit. A second submission
        // must not claim the attempt while the first one parks.
        env.state.subsonic_users.snapshot("music:nora-id").await.expect("warm load");
        let hold =
            env.state.subsonic_users.arm_test_hold("music:nora-id", crate::api::model::TestGatePoint::BeforeCommit);
        // Keeps one receiver alive so the release below still
        // stores its value after the dropped request lets go of
        // its own receiver.
        let _release_keepalive = hold.subscribe_released();
        let state = Arc::clone(&env.state);
        let token = env.nora.clone();
        let uri = format!("/api/v1/me/music/scrobble/{}", ids.alpha);
        let dropped = tokio::spawn(async move {
            let request = Request::builder()
                .method("POST")
                .uri(uri)
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(serde_json::json!({ "time_ms": 9000, "playback_id": "drop-1" }).to_string()))
                .expect("request builds");
            let _ = router(&state).oneshot(request).await;
        });
        for _ in 0..5000 {
            if hold.entered_count() >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(hold.entered_count(), 1, "the submission parks between claim and commit");
        assert_eq!(
            env.state
                .subsonic_users
                .admit_web_play_report_with_claim("music:nora-id", &ids.alpha, true, Some("drop-1"), now_ms(),)
                .0,
            WebPlayAdmission::Dropped,
            "no second submission claims the attempt while the first one parks"
        );
        dropped.abort();
        let _ = dropped.await;
        hold.release();
        let (status, body) = call_jwt(
            &env.state,
            &env.nora,
            "POST",
            &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
            Some(serde_json::json!({ "time_ms": 9100, "playback_id": "drop-1" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "recorded": true }), "the retry counts after the drop");
        let after = env.state.subsonic_users.snapshot("music:nora-id").await.expect("snapshot");
        assert_eq!(after.plays.get(&ids.alpha).map_or(0, |stat| stat.count), 1, "the dropped play counts once");
    }

    #[test]
    fn playback_claim_guard_releases_on_drop_and_confirms_on_confirm() {
        let dir = TempDir::new().expect("temp dir");
        let storage_dir = dir.path().to_path_buf();
        let store = Arc::new(crate::api::model::SubsonicUserState::new(move || storage_dir.clone()));
        store.register_web_playback("music:alice", "song-1", Some("guard-1"), Some(100), 10_000);
        let (admission, claim_token) =
            store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 11_000);
        assert_eq!(admission, WebPlayAdmission::Admitted, "the first submission claims the attempt");
        assert_ne!(claim_token, 0, "admission returns its claim token");
        assert_eq!(
            store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 11_500).0,
            WebPlayAdmission::Dropped,
            "a concurrent duplicate drops while the claim is held"
        );
        // Dropping the guard without a confirm frees the claim.
        let guard =
            PlaybackClaimGuard::new(Arc::clone(&store), "music:alice", "song-1", "guard-1".to_string(), claim_token);
        drop(guard);
        let (admission, claim_token) =
            store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 12_000);
        assert_eq!(admission, WebPlayAdmission::Admitted, "the retry claims again after the drop");
        let guard =
            PlaybackClaimGuard::new(Arc::clone(&store), "music:alice", "song-1", "guard-1".to_string(), claim_token);
        guard.confirm();
        assert_eq!(
            store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 13_000).0,
            WebPlayAdmission::AlreadyRecorded,
            "a confirmed play answers recorded and never releases"
        );
    }

    #[test]
    fn retiring_claim_guard_cannot_release_a_successor_claim() {
        let dir = TempDir::new().expect("temp dir");
        let storage_dir = dir.path().to_path_buf();
        let store = Arc::new(crate::api::model::SubsonicUserState::new(move || storage_dir.clone()));
        store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
        store.register_web_playback("music:alice", "song-1", Some("guard-1"), Some(100), 10_000);
        let (admission, retiring_token) =
            store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 11_000);
        assert_eq!(admission, WebPlayAdmission::Admitted, "the first submission claims the attempt");
        let retiring =
            PlaybackClaimGuard::new(Arc::clone(&store), "music:alice", "song-1", "guard-1".to_string(), retiring_token);
        // The key leaves and returns; the successor claims the same
        // track and playback id under the recreated account.
        store.seed_accounts_for_test(&[("bob", Some("bob"))]);
        store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
        store.register_web_playback("music:alice", "song-1", Some("guard-1"), Some(100), 12_000);
        let (admission, successor_token) =
            store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 12_500);
        assert_eq!(admission, WebPlayAdmission::Admitted, "the successor claims its own attempt");
        assert_ne!(successor_token, retiring_token, "each admission takes a fresh token");
        drop(retiring);
        assert_eq!(
            store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 13_000).0,
            WebPlayAdmission::Dropped,
            "the retiring guard leaves the successor claim held"
        );
        let successor = PlaybackClaimGuard::new(
            Arc::clone(&store),
            "music:alice",
            "song-1",
            "guard-1".to_string(),
            successor_token,
        );
        successor.confirm();
        assert_eq!(
            store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 13_500).0,
            WebPlayAdmission::AlreadyRecorded,
            "the successor confirm records its claim exactly once"
        );
    }

    #[test]
    fn delayed_guard_after_successor_claim_releases_nothing() {
        let dir = TempDir::new().expect("temp dir");
        let storage_dir = dir.path().to_path_buf();
        let store = Arc::new(crate::api::model::SubsonicUserState::new(move || storage_dir.clone()));
        store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
        store.register_web_playback("music:alice", "song-1", Some("guard-1"), Some(100), 10_000);
        let (admission, first_token) =
            store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 11_000);
        assert_eq!(admission, WebPlayAdmission::Admitted, "the first submission claims the attempt");
        assert_ne!(first_token, 0, "the first admission returns its token");
        // The key leaves and returns before the first request builds
        // its guard; the successor claims the same track and id.
        store.seed_accounts_for_test(&[("bob", Some("bob"))]);
        store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
        store.register_web_playback("music:alice", "song-1", Some("guard-1"), Some(100), 12_000);
        let (admission, successor_token) =
            store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 12_500);
        assert_eq!(admission, WebPlayAdmission::Admitted, "the successor claims its own attempt");
        assert_ne!(successor_token, 0);
        assert_ne!(successor_token, first_token, "the successor holds a different token");
        // The first request builds its guard only now, from the
        // token its own admission returned.
        let delayed =
            PlaybackClaimGuard::new(Arc::clone(&store), "music:alice", "song-1", "guard-1".to_string(), first_token);
        drop(delayed);
        assert_eq!(
            store.admit_web_play_report_with_claim("music:alice", "song-1", true, Some("guard-1"), 13_000).0,
            WebPlayAdmission::Dropped,
            "the delayed guard leaves the successor claim held"
        );
    }

    #[tokio::test]
    async fn account_state_io_failure_answers_500_on_web_routes() {
        let env = setup_env().await;
        let ids = &env.ids;
        write_catalog(&env.state, "empty", std::slice::from_ref(&ids.alpha));
        // A directory where the account database belongs: the cold
        // load fails with an Io error before anything commits.
        let stem = tuliprox_core::model::music_state_stem("music:nora-id");
        #[allow(clippy::used_underscore_binding)]
        let db_dir = env._dir.path().join("subsonic").join("users").join(format!("{stem}.db"));
        std::fs::create_dir_all(&db_dir).expect("database path is a directory");
        let (status, body) =
            call_jwt(&env.state, &env.nora, "PUT", &format!("/api/v1/me/music/star/track/{}", ids.alpha), None).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "internal_error" }));
    }

    #[tokio::test]
    async fn overlong_playback_id_submission_uses_the_live_now_playing_row() {
        let env = setup_env().await;
        let ids = &env.ids;
        write_catalog(&env.state, "empty", std::slice::from_ref(&ids.alpha));
        let (status, body) = call_jwt(
            &env.state,
            &env.nora,
            "POST",
            &format!("/api/v1/me/music/now-playing/{}", ids.alpha),
            Some(serde_json::json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body["playback_id"].as_str().is_some_and(|id| id.starts_with("web-")),
            "now playing mints an attempt id: {body}"
        );
        let (status, body) = call_jwt(
            &env.state,
            &env.nora,
            "POST",
            &format!("/api/v1/me/music/scrobble/{}", ids.alpha),
            Some(serde_json::json!({ "time_ms": 9000, "playback_id": "x".repeat(129) })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            serde_json::json!({ "recorded": true }),
            "an overlong id counts as unnamed and uses the live row"
        );
        let after = env.state.subsonic_users.snapshot("music:nora-id").await.expect("snapshot");
        assert_eq!(after.plays.get(&ids.alpha).map_or(0, |stat| stat.count), 1, "the evidenced play counts once");
    }

    #[tokio::test]
    async fn spotify_absent_named_destination_mismatches_without_fetching() {
        let env = setup_env().await;
        let fake = Arc::new(FakeEmbedFetcher::new(Err(EmbedFetchError::Upstream)));
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({
                "link": IMPORT_PLAYLIST_LINK,
                "preview": false,
                "destination_playlist_id": "pl-nope",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body,
            serde_json::json!({ "error": "import_destination_mismatch" }),
            "an already absent named destination mismatches before any fetch"
        );
        assert!(fake.seen_urls().is_empty(), "the embed is never fetched: {:?}", fake.seen_urls());
    }

    #[tokio::test]
    async fn spotify_named_destination_with_wrong_source_mismatches_without_fetching() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists",
            Some(serde_json::json!({ "name": "Plain", "track_ids": [ids.alpha] })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let playlist_id = body["id"].as_str().expect("playlist id").to_string();
        let fake = Arc::new(FakeEmbedFetcher::new(Err(EmbedFetchError::Upstream)));
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({
                "link": IMPORT_PLAYLIST_LINK,
                "preview": false,
                "destination_playlist_id": playlist_id.clone(),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body,
            serde_json::json!({ "error": "import_destination_mismatch" }),
            "a named destination without the Spotify source mismatches before fetching"
        );
        assert!(fake.seen_urls().is_empty(), "the embed is never fetched: {:?}", fake.seen_urls());
        let snapshot = alice_playlists(&env).await;
        let destination =
            snapshot.iter().find(|playlist| playlist.id == playlist_id).expect("the named playlist is still there");
        assert_eq!(destination.entries, [ids.alpha.as_str()], "the destination keeps its rows");
    }

    #[tokio::test]
    async fn spotify_unknown_destination_with_revision_answers_mismatch() {
        let env = setup_env().await;
        let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
            "First Page",
            "playlist",
            &[("Abbey One", "Alpha Artist", 100_000)],
        ))));
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({
                "link": IMPORT_PLAYLIST_LINK,
                "preview": false,
                "destination_playlist_id": "pl-nope",
                "destination_revision": 7,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body,
            serde_json::json!({ "error": "import_destination_mismatch" }),
            "an unknown destination mismatches with or without a revision"
        );
    }

    #[tokio::test]
    async fn playlist_create_answers_the_header_only() {
        let env = setup_env().await;
        let ids = &env.ids;
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists",
            Some(serde_json::json!({ "name": "Fresh", "track_ids": [ids.alpha, ids.zulu] })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["name"], "Fresh");
        assert_eq!(body["song_count"], 2);
        assert_eq!(body["revision"], 1);
        assert!(body.get("items").is_none(), "the create answer carries no track page: {body}");
        let playlist_id = body["id"].as_str().expect("playlist id").to_string();
        let (status, page) = call_jwt(
            &env.state,
            &env.alice,
            "GET",
            &format!("/api/v1/me/music/playlists/{playlist_id}?offset=0&limit=1"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["total"], 2);
        assert_eq!(page["items"].as_array().expect("items").len(), 1);
        assert_eq!(page["items"][0]["id"], ids.alpha);
    }

    #[tokio::test]
    async fn playlist_create_rejects_an_invisible_track_and_a_long_name() {
        let env = setup_env().await;
        let ids = &env.ids;
        let before = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot").playlists.len();
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists",
            Some(serde_json::json!({ "name": "Nope", "track_ids": [ids.other] })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists",
            Some(serde_json::json!({ "name": "x".repeat(257), "track_ids": [ids.alpha] })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body, serde_json::json!({ "error": "name exceeds 256 characters" }));
        let after = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot").playlists.len();
        assert_eq!(after, before, "the rejected creates stored nothing");
    }

    #[tokio::test]
    async fn playlist_positional_ops_reject_a_stale_view_revision() {
        let env = setup_env().await;
        let ids = &env.ids;
        let seed_entries = vec![ids.alpha.clone(), ids.zulu.clone()];
        env.state
            .subsonic_users
            .update("music:alice-id", move |data| {
                data.upsert_playlist(PlaylistData {
                    id: "pl-view".to_string(),
                    name: "View Bound".to_string(),
                    comment: None,
                    public: false,
                    created_ms: 1_000,
                    changed_ms: 2_000,
                    entries: seed_entries,
                    source_url: None,
                    order: 91,
                    revision: 3,
                });
                Ok(())
            })
            .await
            .expect("seed playlist");
        let (status, page) =
            call_jwt(&env.state, &env.alice, "GET", "/api/v1/me/music/playlists/pl-view?offset=0&limit=50", None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let view_revision = page["view_revision"].as_i64().expect("view revision in the page answer");
        assert_ne!(view_revision, 0, "the page answer exposes the catalog view revision");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-view/ops",
            Some(serde_json::json!({
                "revision": 3,
                "view_revision": view_revision + 1,
                "ops": [{ "op": "remove_at", "positions": [0] }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "playlist_superseded");
        let (status, body) = call_jwt(
            &env.state,
            &env.alice,
            "POST",
            "/api/v1/me/music/playlists/pl-view/ops",
            Some(serde_json::json!({
                "revision": 3,
                "view_revision": view_revision,
                "ops": [{ "op": "remove_at", "positions": [0] }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["song_count"], 1);
        assert_eq!(body["view_revision"].as_i64(), Some(view_revision));
    }
    async fn persist_radio_station(state: &Arc<AppState>, target_name: &str, station_name: &str) {
        use shared::model::{PlaylistGroup, PlaylistItem, PlaylistItemHeader, PlaylistItemType, XtreamCluster};
        let station_id = shared::model::radio_station_id("test-radio", station_name);
        let url: Arc<str> = shared::model::radio_station_url(&station_id).into();
        let mut groups = vec![PlaylistGroup {
            id: 0,
            title: Arc::from("test-radio"),
            channels: vec![PlaylistItem {
                header: PlaylistItemHeader {
                    uuid: shared::utils::generate_local_playlist_uuid("test-radio", PlaylistItemType::Live, &url),
                    id: station_id.clone().into(),
                    name: Arc::from(station_name),
                    title: Arc::from(station_name),
                    group: Arc::from("test-radio"),
                    logo: Arc::from(""),
                    input_url: Arc::clone(&url),
                    url,
                    xtream_cluster: XtreamCluster::Live,
                    item_type: PlaylistItemType::Live,
                    input_name: Arc::from("test-radio"),
                    ..PlaylistItemHeader::default()
                },
            }],
            xtream_cluster: XtreamCluster::Live,
        }];
        let target = make_target(1, target_name);
        tuliprox_repository::persist_playlist(
            &state.app_config,
            &mut groups,
            None,
            &target,
            Some(&state.playlists),
            tuliprox_repository::TargetPlaylistPersistOptions::default(),
        )
        .await
        .expect("radio playlist persists");
    }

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
        let prefix = format!(
            "/api/v1/music/radio/{}?s={}&token=",
            encode_path_segment(&jazz_id),
            subject_handle("music:alice-id")
        );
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
        let (status, _, _) = call_media(
            &env.state,
            &format!("/api/v1/music/radio/{}?s={alice_handle}", encode_path_segment(&jazz_id)),
            &[],
        )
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

    fn admin_router(state: &Arc<AppState>) -> axum::Router {
        axum::Router::new()
            .nest("/api/v1", admin_music_api_register_with_permissions(state))
            .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
            .with_state(Arc::clone(state))
    }

    fn admin_token(env: &Env, permission: Permission) -> String {
        let web_auth = env
            .state
            .app_config
            .config
            .load()
            .web_ui
            .as_ref()
            .expect("web ui")
            .auth
            .as_ref()
            .expect("web auth")
            .clone();
        let pwd_version = web_auth.pwd_version_for("admin-reader").unwrap_or(0);
        crate::auth::create_jwt_web_user(
            &web_auth,
            "admin-reader",
            permission.into(),
            pwd_version,
            UserId::from("web:reader"),
        )
        .expect("jwt")
    }

    async fn get_admin(state: &Arc<AppState>, token: Option<&str>, uri: &str) -> (StatusCode, serde_json::Value) {
        let mut builder = Request::builder().method("GET").uri(uri);
        if let Some(token) = token {
            builder = builder.header("Authorization", format!("Bearer {token}"));
        }
        let request = builder.body(Body::empty()).expect("request builds");
        let response = admin_router(state).oneshot(request).await.expect("router answers");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 10_000_000).await.expect("body reads");
        let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, value)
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
        let denied = resolve_admin_media_user(
            &env.state,
            "musiconly",
            "user:local",
            &token,
            scope::ADMIN_MUSIC_COVER,
            "cover-1",
        )
        .await;
        assert_eq!(
            denied.err().map(|response| response.status()),
            Some(StatusCode::FORBIDDEN),
            "no live account named local holds PlaylistRead, so the token must not resolve"
        );
    }

    #[tokio::test]
    async fn admin_music_api_serves_the_exact_catalog_of_music_only_and_mixed_targets() {
        let env = setup_env().await;
        let reader = admin_token(&env, Permission::PlaylistRead);
        let expected_albums =
            vec![env.ids.abbey_album.clone(), env.ids.middle_album.clone(), env.ids.zoo_album.clone()];

        for target in ["musiconly", "main"] {
            let (status, body) =
                get_admin(&env.state, Some(&reader), &format!("/api/v1/admin/music/{target}/albums")).await;
            assert_eq!(status, StatusCode::OK, "{target}: {body}");
            assert_eq!(item_ids(&body), expected_albums, "{target}");
            assert_eq!(body["total"], 3, "{target}");

            let (status, body) =
                get_admin(&env.state, Some(&reader), &format!("/api/v1/admin/music/{target}/songs?sort=title")).await;
            assert_eq!(status, StatusCode::OK, "{target}: {body}");
            assert_eq!(
                titles(body["items"].as_array().expect("items array")),
                vec!["Abbey One", "Abbey Two", "Alpha Song", "Middle Song", "Zulu Song"],
                "{target}"
            );

            let (status, body) = get_admin(
                &env.state,
                Some(&reader),
                &format!("/api/v1/admin/music/{target}/albums/{}", env.ids.abbey_album),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{target}: {body}");
            let track_ids: Vec<String> = body["tracks"]
                .as_array()
                .expect("tracks array")
                .iter()
                .map(|track| track["id"].as_str().expect("track id").to_string())
                .collect();
            assert_eq!(track_ids, vec![env.ids.abbey_one.clone(), env.ids.abbey_two.clone()], "{target}");
            assert!(!body["album"]["starred"].as_bool().expect("starred flag"), "{target} ships no user stars");
            assert_eq!(body["album"]["rating"], 0, "{target}");

            let (status, body) =
                get_admin(&env.state, Some(&reader), &format!("/api/v1/admin/music/{target}/search?q=abbey")).await;
            assert_eq!(status, StatusCode::OK, "{target}: {body}");
            let search_album_ids: Vec<String> = body["albums"]
                .as_array()
                .expect("search albums array")
                .iter()
                .map(|album| album["id"].as_str().expect("album id").to_string())
                .collect();
            assert_eq!(search_album_ids, vec![env.ids.abbey_album.clone()], "{target}");

            let (status, body) =
                get_admin(&env.state, Some(&reader), &format!("/api/v1/admin/music/{target}/home")).await;
            assert_eq!(status, StatusCode::OK, "{target}: {body}");
            let recent_ids: Vec<String> = body["recently_added"]
                .as_array()
                .expect("recently added array")
                .iter()
                .map(|album| album["id"].as_str().expect("album id").to_string())
                .collect();
            assert_eq!(recent_ids, expected_albums.iter().rev().cloned().collect::<Vec<_>>(), "{target}");
            assert_eq!(body["quick_picks"].as_array().expect("quick picks").len(), 0, "{target} has no play history");
            let genre_names: Vec<&str> = body["genres"]
                .as_array()
                .expect("genres")
                .iter()
                .map(|g| g["name"].as_str().expect("genre name"))
                .collect();
            assert_eq!(genre_names, vec!["Jazz", "Rock", "Pop"], "{target}");

            let (status, body) =
                get_admin(&env.state, Some(&reader), &format!("/api/v1/admin/music/{target}/playlists")).await;
            assert_eq!(status, StatusCode::OK, "{target}: {body}");
            assert_eq!(body["total"], 0, "{target} owns no playlists");
        }
    }

    #[tokio::test]
    async fn admin_music_api_answers_404_without_music_and_rejects_non_admin_tokens() {
        let env = setup_env().await;
        let reader = admin_token(&env, Permission::PlaylistRead);

        for target in ["plain", "nosuchtarget"] {
            let (status, body) =
                get_admin(&env.state, Some(&reader), &format!("/api/v1/admin/music/{target}/albums")).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{target}: {body}");
            assert_eq!(body["error"], "music_not_available", "{target}");
        }

        let (status, _) = get_admin(&env.state, None, "/api/v1/admin/music/musiconly/albums").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "no token");

        let (status, _) = get_admin(&env.state, Some(&env.alice), "/api/v1/admin/music/musiconly/albums").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "api user token without playlist read");

        let epg_only = admin_token(&env, Permission::EpgRead);
        let (status, _) = get_admin(&env.state, Some(&epg_only), "/api/v1/admin/music/musiconly/albums").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "epg read alone");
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

    #[tokio::test]
    async fn web_ui_music_serves_without_a_subsonic_block_while_rest_answers_404() {
        let env = setup_env().await;
        assert!(env.state.app_config.config.load().subsonic.is_none(), "the fixture carries no subsonic block");

        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/albums").await;
        assert_eq!(status, StatusCode::OK, "web ui music: {body}");
        assert_eq!(body["total"], 3);

        let rest_router = crate::api::endpoints::music::subsonic::subsonic_api_register()
            .with_state(Arc::clone(&env.state))
            .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
        let request = Request::builder()
            .method("GET")
            .uri("/rest/ping.view?u=alice&t=00&s=x&v=1.16.1&c=tester&f=json")
            .body(Body::empty())
            .expect("request builds");
        let response = rest_router.oneshot(request).await.expect("router answers");
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "rest stays off without the switch");
    }
}
