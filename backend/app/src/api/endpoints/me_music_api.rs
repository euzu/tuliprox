//! Music browse API for the Web UI under `/api/v1/me/music/*`.
//!
//! The routes read the same per-target music view and the same
//! per-user music state as the Subsonic API, so a user only ever
//! sees the music of the user's own target. Lists are server-paged
//! with `offset` and `limit` (default 50, maximum 500); a limit of
//! 0 or a malformed number answers 400, a limit above 500 clamps to
//! 500. Errors answer `{ "error": "<code>" }` as JSON.

use super::subsonic_api::{
    browsing::{user_album_list, UserAlbumList},
    lyrics::sidecar_lrc,
    model::{album_id3, artist_id3, track_child_view},
    user::{album_annotations, all_user_states, artist_annotations, playlist_owner, track_annotations, visible_tracks},
};
use crate::api::{
    auth_middleware::ApiUserContext,
    model::{AppState, MusicView, PlaylistData, UserStateData, UserStateError},
};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json, Router,
};
use shared::model::{
    MusicAlbumDetailDto, MusicAlbumDto, MusicArtistDetailDto, MusicArtistDto, MusicErrorDto, MusicGenreDetailDto,
    MusicGenreDto, MusicHomeDto, MusicLyricsDto, MusicLyricsLineDto, MusicPageDto, MusicPlaylistDetailDto,
    MusicPlaylistDto, MusicSearchDto, MusicTrackDto,
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tuliprox_library::library::music_index::{
    AlbumListQuery, AlbumListType, MusicAlbum, MusicArtist, MusicGenre, MusicTrack, SearchQuery,
};

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 500;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const QUICK_PICKS_CAP: usize = 20;
const LISTEN_AGAIN_CAP: usize = 12;
const FORGOTTEN_CAP: usize = 20;
const RECENTLY_ADDED_CAP: usize = 12;
const HOME_GENRES_CAP: usize = 12;

type Params = HashMap<String, String>;

fn error_response(status: StatusCode, code: &str) -> Response {
    (status, Json(MusicErrorDto { error: code.to_string() })).into_response()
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

/// Parses `sort` against the allowed values of one endpoint.
#[allow(clippy::result_large_err)]
fn parse_sort<'a>(params: &'a Params, allowed: &[&str], default: &'a str) -> Result<&'a str, Response> {
    match params.get("sort") {
        Some(raw) if allowed.contains(&raw.as_str()) => Ok(raw.as_str()),
        Some(_) => Err(bad_request("invalid_sort")),
        None => Ok(default),
    }
}

/// One page slice of a full ordered list, with the pre-page total.
fn page_of<T: Clone + PartialEq>(items: &[T], offset: usize, limit: usize) -> MusicPageDto<T> {
    MusicPageDto { items: items.iter().skip(offset).take(limit).cloned().collect(), total: items.len() }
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

/// The stored state of the requesting user, only for the
/// incarnation captured at access resolution. A recreated account
/// under the same name has no access to the old state.
#[allow(clippy::result_large_err)]
async fn load_data(state: &AppState, access: &MusicAccess) -> Result<UserStateData, Response> {
    match state.subsonic_users.read_if_epoch(&access.key, access.epoch, Clone::clone).await {
        Ok(Some(data)) => Ok(data),
        Ok(None) | Err(UserStateError::Stale | UserStateError::Retired) => Err(music_not_available()),
        Err(err) => {
            log::warn!("music user state load failed: {err}");
            Err(error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"))
        }
    }
}

/// Track DTO from the shared Subsonic conversion, so album labels,
/// genre, artist and cover follow the view exactly like `/rest`.
fn track_dto(view: &MusicView, data: &UserStateData, track: &MusicTrack) -> MusicTrackDto {
    let child = track_child_view(view, track, Some(&track_annotations(data, track)));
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
    }
}

/// Album DTO from the shared Subsonic conversion over the view album.
fn album_dto(view: &MusicView, data: &UserStateData, album: &MusicAlbum) -> MusicAlbumDto {
    let converted = album_id3(view.index(), album, Some(&album_annotations(data, view.index(), album)));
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
    }
}

/// Artist DTO from the shared Subsonic conversion over the view artist.
fn artist_dto(data: &UserStateData, artist: &MusicArtist) -> MusicArtistDto {
    let converted = artist_id3(artist, Some(&artist_annotations(data, artist)));
    MusicArtistDto {
        id: converted.id,
        name: converted.name,
        cover_id: converted.cover_art,
        album_count: converted.album_count,
        starred: converted.starred.is_some(),
        rating: converted.user_rating.unwrap_or(0),
    }
}

fn genre_dto(genre: &MusicGenre) -> MusicGenreDto {
    MusicGenreDto {
        name: genre.name.to_string(),
        song_count: u64::try_from(genre.song_count).unwrap_or(u64::MAX),
        album_count: u64::try_from(genre.album_count).unwrap_or(u64::MAX),
    }
}

/// Playlist DTO with counts from visible tracks only.
fn playlist_dto(view: &MusicView, playlist: &PlaylistData, owner: &str) -> MusicPlaylistDto {
    let tracks = visible_tracks(view, &playlist.entries);
    MusicPlaylistDto {
        id: playlist.id.clone(),
        name: playlist.name.clone(),
        comment: playlist.comment.clone(),
        owner: owner.to_string(),
        public: playlist.public,
        song_count: u64::try_from(tracks.len()).unwrap_or(u64::MAX),
        duration_secs: tracks.iter().map(|track| u64::from(track.duration_secs.unwrap_or(0))).sum(),
        created_ms: playlist.created_ms,
        changed_ms: playlist.changed_ms,
    }
}

fn track_dtos<'a>(
    view: &MusicView,
    data: &UserStateData,
    tracks: impl Iterator<Item = &'a MusicTrack>,
) -> Vec<MusicTrackDto> {
    tracks.map(|track| track_dto(view, data, track)).collect()
}

/// Visible track index positions by track id, built once per home
/// ranking so the play history never scans the catalog per play.
fn visible_index_by_id(view: &MusicView) -> HashMap<String, usize> {
    view.visible_track_indices()
        .iter()
        .filter_map(|position| view.index().tracks().get(*position).map(|track| (track.id.to_string(), *position)))
        .collect()
}

/// Quick picks: each counted play weighs `0.5^(age_days/14)`, so a
/// play loses half its weight every two weeks. Tracks that are no
/// longer visible never rank. Ties break by the latest play, then
/// by title and id, so the order is stable for a fixed `now_ms`.
#[allow(clippy::cast_precision_loss)]
fn quick_pick_indices(view: &MusicView, data: &UserStateData, now_ms: i64) -> Vec<usize> {
    let by_id = visible_index_by_id(view);
    let mut weights: HashMap<usize, f64> = HashMap::new();
    let mut latest: HashMap<usize, i64> = HashMap::new();
    for (track_id, played_at_ms) in &data.recent_plays {
        let Some(position) = by_id.get(track_id) else { continue };
        let age_days = now_ms.saturating_sub(*played_at_ms).max(0) as f64 / DAY_MS as f64;
        *weights.entry(*position).or_insert(0.0) += 0.5_f64.powf(age_days / 14.0);
        let entry = latest.entry(*position).or_insert(*played_at_ms);
        *entry = (*entry).max(*played_at_ms);
    }
    let mut ranked: Vec<(usize, f64, i64)> = weights
        .into_iter()
        .map(|(position, weight)| (position, weight, latest.get(&position).copied().unwrap_or(0)))
        .collect();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then_with(|| b.2.cmp(&a.2)).then_with(|| {
            let title = |position: usize| view.index().tracks()[position].title.to_lowercase();
            let id = |position: usize| view.index().tracks()[position].id.clone();
            title(a.0).cmp(&title(b.0)).then_with(|| id(a.0).cmp(&id(b.0)))
        })
    });
    ranked.into_iter().take(QUICK_PICKS_CAP).map(|(position, _, _)| position).collect()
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
/// Most played first, then the oldest last play.
fn forgotten_favourite_indices(view: &MusicView, data: &UserStateData, now_ms: i64) -> Vec<usize> {
    let cutoff = now_ms.saturating_sub(60 * DAY_MS);
    let mut candidates: Vec<(usize, u64, i64)> = Vec::new();
    for position in view.visible_track_indices().iter().copied() {
        let Some(track) = view.index().tracks().get(position) else { continue };
        let stat = data.plays.get(track.id.as_ref());
        let play_count = stat.map_or(0, |stat| stat.count);
        if !data.starred.contains_key(track.id.as_ref()) && play_count < 3 {
            continue;
        }
        let last_ms = stat.map_or(i64::MIN, |stat| stat.last_ms);
        if last_ms >= cutoff {
            continue;
        }
        candidates.push((position, play_count, last_ms));
    }
    candidates.sort_by(|a, b| {
        b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)).then_with(|| {
            let title = |position: usize| view.index().tracks()[position].title.to_lowercase();
            let id = |position: usize| view.index().tracks()[position].id.clone();
            title(a.0).cmp(&title(b.0)).then_with(|| id(a.0).cmp(&id(b.0)))
        })
    });
    candidates.into_iter().take(FORGOTTEN_CAP).map(|(position, _, _)| position).collect()
}

/// Recently added albums by catalog add time, newest first.
fn recently_added_album_indices(view: &MusicView) -> Vec<usize> {
    let albums: Vec<usize> = view
        .visible_album_indices()
        .iter()
        .copied()
        .filter(|position| view.album_by_index(*position).is_some())
        .collect();
    let mut keyed: Vec<(usize, std::cmp::Reverse<i64>, String, std::sync::Arc<str>)> = albums
        .iter()
        .filter_map(|position| {
            view.album_by_index(*position)
                .map(|album| (*position, std::cmp::Reverse(album.created), album.name.to_lowercase(), album.id.clone()))
        })
        .collect();
    keyed.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)).then_with(|| a.3.cmp(&b.3)));
    keyed.into_iter().take(RECENTLY_ADDED_CAP).map(|(position, _, _, _)| position).collect()
}

/// The home aggregation for one request at `now_ms`.
fn home_dto(view: &MusicView, data: &UserStateData, now_ms: i64) -> MusicHomeDto {
    let index = view.index();
    let mut genres: Vec<MusicGenre> = view.genres().to_vec();
    genres.sort_by(|a, b| {
        b.song_count
            .cmp(&a.song_count)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.name.cmp(&b.name)))
    });
    genres.truncate(HOME_GENRES_CAP);
    MusicHomeDto {
        quick_picks: quick_pick_indices(view, data, now_ms)
            .iter()
            .filter_map(|position| index.tracks().get(*position))
            .map(|track| track_dto(view, data, track))
            .collect(),
        listen_again: listen_again_album_indices(view, data)
            .iter()
            .filter_map(|position| view.album_by_index(*position))
            .map(|album| album_dto(view, data, album))
            .collect(),
        forgotten_favourites: forgotten_favourite_indices(view, data, now_ms)
            .iter()
            .filter_map(|position| index.tracks().get(*position))
            .map(|track| track_dto(view, data, track))
            .collect(),
        recently_added: recently_added_album_indices(view)
            .iter()
            .filter_map(|position| view.album_by_index(*position))
            .map(|album| album_dto(view, data, album))
            .collect(),
        genres: genres.iter().map(genre_dto).collect(),
    }
}

async fn get_home(State(state): State<Arc<AppState>>, api_user: ApiUserContext) -> Response {
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    match load_data(&state, &access).await {
        Ok(data) => Json(home_dto(&access.view, &data, now_ms())).into_response(),
        Err(response) => response,
    }
}

async fn get_albums(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Query(params): Query<Params>,
) -> Response {
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let (offset, limit) = match parse_paging(&params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let sort = match parse_sort(&params, &["name", "artist", "year", "recent", "frequent", "random"], "name") {
        Ok(sort) => sort,
        Err(response) => return response,
    };
    let data = match load_data(&state, &access).await {
        Ok(data) => data,
        Err(response) => return response,
    };
    let view = &access.view;
    let ordered: Vec<usize> = match sort {
        "recent" => user_album_list(view, view.index(), &data, UserAlbumList::Recent, None),
        "frequent" => user_album_list(view, view.index(), &data, UserAlbumList::Frequent, None),
        _ => {
            let list_type = match sort {
                "artist" => AlbumListType::AlphabeticalByArtist,
                "year" => AlbumListType::ByYear,
                "random" => AlbumListType::Random,
                _ => AlbumListType::AlphabeticalByName,
            };
            view.album_list(AlbumListQuery {
                list_type,
                offset: 0,
                size: usize::MAX,
                music_folder_id: None,
                from_year: None,
                to_year: None,
                genre: None,
                seed: fastrand::u64(..),
            })
        }
    };
    let page = page_of(&ordered, offset, limit);
    let items = page
        .items
        .iter()
        .filter_map(|position| view.album_by_index(*position))
        .map(|album| album_dto(view, &data, album))
        .collect();
    Json(MusicPageDto { items, total: page.total }).into_response()
}

async fn get_album(State(state): State<Arc<AppState>>, api_user: ApiUserContext, Path(id): Path<String>) -> Response {
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let data = match load_data(&state, &access).await {
        Ok(data) => data,
        Err(response) => return response,
    };
    let view = &access.view;
    let Some(album) = view.album_by_id(&id) else { return not_found() };
    let dto = MusicAlbumDetailDto {
        album: album_dto(view, &data, album),
        tracks: track_dtos(
            view,
            &data,
            album.track_ids.iter().filter_map(|position| view.index().tracks().get(*position)),
        ),
    };
    Json(dto).into_response()
}

async fn get_artists(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Query(params): Query<Params>,
) -> Response {
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let (offset, limit) = match parse_paging(&params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let data = match load_data(&state, &access).await {
        Ok(data) => data,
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
    let items = page
        .items
        .iter()
        .filter_map(|position| view.artist_by_index(*position))
        .map(|artist| artist_dto(&data, artist))
        .collect();
    Json(MusicPageDto { items, total: page.total }).into_response()
}

/// Top tracks of one artist from the user's plays: credited
/// tracks with a play count, most played first.
fn top_track_indices(view: &MusicView, data: &UserStateData, artist_position: usize) -> Vec<usize> {
    let mut scored: Vec<(usize, u64, i64)> = Vec::new();
    for position in view.visible_track_indices().iter().copied() {
        let Some(track) = view.index().tracks().get(position) else { continue };
        if !track.artist_ids.contains(&artist_position) && !track.album_artist_ids.contains(&artist_position) {
            continue;
        }
        if let Some(stat) = data.plays.get(track.id.as_ref()) {
            if stat.count > 0 {
                scored.push((position, stat.count, stat.last_ms));
            }
        }
    }
    scored.sort_by(|a, b| {
        b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)).then_with(|| {
            let title = |position: usize| view.index().tracks()[position].title.to_lowercase();
            let id = |position: usize| view.index().tracks()[position].id.clone();
            title(a.0).cmp(&title(b.0)).then_with(|| id(a.0).cmp(&id(b.0)))
        })
    });
    scored.into_iter().map(|(position, _, _)| position).collect()
}

async fn get_artist(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(id): Path<String>,
    Query(params): Query<Params>,
) -> Response {
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let (offset, limit) = match parse_paging(&params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let data = match load_data(&state, &access).await {
        Ok(data) => data,
        Err(response) => return response,
    };
    let view = &access.view;
    let Some(artist) = view.artist_by_id(&id) else { return not_found() };
    let artist_position = view.index().artists().iter().position(|candidate| candidate.id == artist.id);
    let ordered = artist_position.map_or_else(Vec::new, |position| top_track_indices(view, &data, position));
    let page = page_of(&ordered, offset, limit);
    let dto = MusicArtistDetailDto {
        artist: artist_dto(&data, artist),
        albums: artist
            .album_ids
            .iter()
            .filter_map(|position| view.album_by_index(*position))
            .map(|album| album_dto(view, &data, album))
            .collect(),
        top_tracks: page
            .items
            .iter()
            .filter_map(|position| view.index().tracks().get(*position))
            .map(|track| track_dto(view, &data, track))
            .collect(),
    };
    Json(dto).into_response()
}

async fn get_songs(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Query(params): Query<Params>,
) -> Response {
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let (offset, limit) = match parse_paging(&params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let sort = match parse_sort(&params, &["title", "artist", "recent"], "title") {
        Ok(sort) => sort,
        Err(response) => return response,
    };
    let data = match load_data(&state, &access).await {
        Ok(data) => data,
        Err(response) => return response,
    };
    let view = &access.view;
    let index = view.index();
    let mut ordered: Vec<usize> = view.visible_track_indices().to_vec();
    match sort {
        "artist" => {
            ordered.sort_by_cached_key(|position| {
                let track = &index.tracks()[*position];
                let artist = track
                    .artist_ids
                    .first()
                    .and_then(|artist_position| index.artists().get(*artist_position))
                    .map_or_else(String::new, |artist| artist.name.to_lowercase());
                (artist, track.title.to_lowercase(), track.id.clone())
            });
        }
        "recent" => {
            ordered.sort_by_cached_key(|position| {
                let track = &index.tracks()[*position];
                let last_ms = data.plays.get(track.id.as_ref()).map_or(0, |stat| stat.last_ms);
                (std::cmp::Reverse(last_ms), track.title.to_lowercase(), track.id.clone())
            });
        }
        _ => {
            ordered.sort_by_cached_key(|position| {
                let track = &index.tracks()[*position];
                (track.title.to_lowercase(), track.id.clone())
            });
        }
    }
    let page = page_of(&ordered, offset, limit);
    let items = page
        .items
        .iter()
        .filter_map(|position| index.tracks().get(*position))
        .map(|track| track_dto(view, &data, track))
        .collect();
    Json(MusicPageDto { items, total: page.total }).into_response()
}

async fn get_genres(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Query(params): Query<Params>,
) -> Response {
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let (offset, limit) = match parse_paging(&params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let view = &access.view;
    let mut ordered: Vec<MusicGenre> = view.genres().to_vec();
    ordered.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.name.cmp(&b.name)));
    let page = page_of(&ordered, offset, limit);
    Json(MusicPageDto { items: page.items.iter().map(genre_dto).collect::<Vec<_>>(), total: page.total })
        .into_response()
}

async fn get_genre(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(name): Path<String>,
    Query(params): Query<Params>,
) -> Response {
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let (offset, limit) = match parse_paging(&params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let data = match load_data(&state, &access).await {
        Ok(data) => data,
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
    let dto = MusicGenreDetailDto {
        genre: genre_dto(&genre),
        albums: album_indices
            .iter()
            .filter_map(|position| view.album_by_index(*position))
            .map(|album| album_dto(view, &data, album))
            .collect(),
        songs: track_dtos(view, &data, song_indices.iter().filter_map(|position| view.index().tracks().get(*position))),
        albums_total: genre.album_count,
        songs_total: genre.song_count,
    };
    Json(dto).into_response()
}

async fn get_playlists(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Query(params): Query<Params>,
) -> Response {
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let (offset, limit) = match parse_paging(&params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let data = match load_data(&state, &access).await {
        Ok(data) => data,
        Err(response) => return response,
    };
    let view = &access.view;
    let username = api_user.user.username.clone();
    let mut playlists: Vec<MusicPlaylistDto> =
        data.playlists.iter().map(|playlist| playlist_dto(view, playlist, &username)).collect();
    for (owner, other) in all_user_states(&state).await {
        if owner == username {
            continue;
        }
        for playlist in &other.playlists {
            if playlist.public {
                playlists.push(playlist_dto(view, playlist, &owner));
            }
        }
    }
    // The listing await can outlive the account: when the
    // incarnation changed meanwhile, the copied own playlists
    // belong to a deleted account and the call answers not found
    // instead of serving them.
    match state.subsonic_users.read_if_epoch(&access.key, access.epoch, |_| ()).await {
        Ok(Some(())) => {}
        Ok(None) | Err(UserStateError::Stale | UserStateError::Retired) => return music_not_available(),
        Err(err) => {
            log::warn!("music user state load failed: {err}");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
        }
    }
    Json(page_of(&playlists, offset, limit)).into_response()
}

async fn get_playlist(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(id): Path<String>,
) -> Response {
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let data = match load_data(&state, &access).await {
        Ok(data) => data,
        Err(response) => return response,
    };
    let view = &access.view;
    if let Some(playlist) = data.playlists.iter().find(|playlist| playlist.id == id) {
        let dto = MusicPlaylistDetailDto {
            playlist: playlist_dto(view, playlist, &api_user.user.username),
            tracks: track_dtos(view, &data, visible_tracks(view, &playlist.entries).into_iter()),
        };
        return Json(dto).into_response();
    }
    if let Some((owner, playlist)) = playlist_owner(&state, &id).await {
        if playlist.public {
            let dto = MusicPlaylistDetailDto {
                playlist: playlist_dto(view, &playlist, &owner),
                tracks: track_dtos(view, &data, visible_tracks(view, &playlist.entries).into_iter()),
            };
            return Json(dto).into_response();
        }
    }
    not_found()
}

async fn get_search(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Query(params): Query<Params>,
) -> Response {
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let (offset, limit) = match parse_paging(&params) {
        Ok(paging) => paging,
        Err(response) => return response,
    };
    let query = match params.get("q") {
        Some(query) if !query.trim().is_empty() => query.clone(),
        _ => return bad_request("missing_query"),
    };
    let data = match load_data(&state, &access).await {
        Ok(data) => data,
        Err(response) => return response,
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
    let dto = MusicSearchDto {
        songs: track_dtos(
            view,
            &data,
            results.songs.items.iter().filter_map(|position| view.index().tracks().get(*position)),
        ),
        albums: results
            .albums
            .items
            .iter()
            .filter_map(|position| view.album_by_index(*position))
            .map(|album| album_dto(view, &data, album))
            .collect(),
        artists: results
            .artists
            .items
            .iter()
            .filter_map(|position| view.artist_by_index(*position))
            .map(|artist| artist_dto(&data, artist))
            .collect(),
        songs_total: results.songs.total,
        albums_total: results.albums.total,
        artists_total: results.artists.total,
    };
    Json(dto).into_response()
}

async fn get_lyrics(
    State(state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(track_id): Path<String>,
) -> Response {
    let access = match resolve_access(&state, &api_user).await {
        Ok(access) => access,
        Err(response) => return response,
    };
    let view = &access.view;
    let Some(track) = view.track_by_id(&track_id).cloned() else { return not_found() };
    let dto = if let Some(parsed) = sidecar_lrc(&state, &track).await {
        MusicLyricsDto {
            track_id: track_id.clone(),
            synced: true,
            offset_ms: parsed.offset_ms,
            lines: parsed
                .lines
                .iter()
                .map(|line| MusicLyricsLineDto { start_ms: Some(line.start_ms), value: line.value.clone() })
                .collect(),
        }
    } else {
        let lines = track.lyrics.as_ref().filter(|text| !text.trim().is_empty()).map_or_else(Vec::new, |text| {
            text.lines().map(|line| MusicLyricsLineDto { start_ms: None, value: line.to_string() }).collect()
        });
        MusicLyricsDto { track_id, synced: false, offset_ms: 0, lines }
    };
    Json(dto).into_response()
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
}

#[cfg(test)]
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
mod tests {
    use super::*;
    use crate::{
        api::model::{create_test_app_state, PlayStat, TargetMusicSet},
        auth::create_jwt_api_user,
        model::{
            ApiProxyConfig, Config, ConfigSource, ConfigTarget, LibraryConfig, LibraryMetadataConfig,
            LibraryPlaylistConfig, LibraryScanDirectory, SourcesConfig,
        },
    };
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
    };
    use shared::model::{
        ApiProxyConfigDto, LibraryContentType, PlayerCapabilitiesDto, PlayerFeaturesDto, ProxyUserCredentialsDto,
        TargetUserDto, UserId, WebAuthConfigDto, WebUiConfigDto, XtreamTargetOutputDto,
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

    /// Six tracks: Abbey (Alpha Artist, Jazz, 1969, created 100),
    /// Zoo (Beta Band, Rock, 1975, created 400), Middle (Solo,
    /// Pop, 2000, created 300) and one other-target track.
    fn build_test_index(lib: &std::path::Path) -> MusicIndex {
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
        MusicIndex::build(
            &entries,
            &[MusicScanDir {
                path: base,
                name: String::new(),
                content_type: LibraryContentType::Music,
                recursive: true,
            }],
            "The",
        )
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
            }),
            ..Default::default()
        };
        config.backup_dir = Some(dir.path().join("backup").to_string_lossy().into_owned());
        let state = create_test_app_state(config);
        state.app_config.sources.store(Arc::new(SourcesConfig {
            inputs: Vec::new(),
            sources: vec![ConfigSource {
                inputs: Vec::new(),
                targets: vec![make_target(1, "main"), make_target(2, "other"), make_target(3, "empty")],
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

        let index = build_test_index(lib.path());
        let ids = ids_of(&index);
        let generation = state.music_index.begin_rebuild();
        assert!(state.music_index.publish(generation, index.clone()), "index publishes");
        write_catalog(
            &state,
            "main",
            &[ids.abbey_one.clone(), ids.abbey_two.clone(), ids.alpha.clone(), ids.zulu.clone(), ids.middle.clone()],
        );
        write_catalog(&state, "other", std::slice::from_ref(&ids.other));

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
                data.plays.insert(abbey_one.clone(), PlayStat { count: 5, last_ms: now - 70 * DAY });
                data.plays.insert(alpha.clone(), PlayStat { count: 4, last_ms: now - 61 * DAY });
                data.plays.insert(zulu.clone(), PlayStat { count: 2, last_ms: now - DAY });
                data.plays.insert(middle.clone(), PlayStat { count: 4, last_ms: now - 10 * DAY });
                data.starred.insert(abbey_one.clone(), now - 90 * DAY);
                data.starred.insert(abbey_two.clone(), now - 90 * DAY);
                data.starred.insert(middle.clone(), now - 90 * DAY);
                data.ratings.insert(zulu.clone(), 5);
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
                data.playlists.push(PlaylistData {
                    id: "pl-mine".to_string(),
                    name: "Mine".to_string(),
                    comment: None,
                    public: false,
                    created_ms: 1_000,
                    changed_ms: 2_000,
                    entries: vec![abbey_one.clone(), other.clone(), zulu.clone()],
                });
                data.playlists.push(PlaylistData {
                    id: "pl-alice-public".to_string(),
                    name: "Alice Public".to_string(),
                    comment: Some("shared".to_string()),
                    public: true,
                    created_ms: 3_000,
                    changed_ms: 4_000,
                    entries: vec![alpha.clone()],
                });
                Ok(())
            })
            .await
            .expect("alice state seeds");
        state
            .subsonic_users
            .update("music:mallory-id", move |data| {
                data.playlists.push(PlaylistData {
                    id: "pl-public".to_string(),
                    name: "Mallory Public".to_string(),
                    comment: None,
                    public: true,
                    created_ms: 5_000,
                    changed_ms: 6_000,
                    entries: vec![other_kept.clone(), abbey_one_kept],
                });
                data.playlists.push(PlaylistData {
                    id: "pl-private".to_string(),
                    name: "Mallory Private".to_string(),
                    comment: None,
                    public: false,
                    created_ms: 7_000,
                    changed_ms: 8_000,
                    entries: vec![other_kept],
                });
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
        assert_eq!(titles(body["tracks"].as_array().expect("tracks")), vec!["Abbey One", "Zulu Song"]);

        let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/playlists/pl-public").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["owner"], "mallory");
        assert_eq!(titles(body["tracks"].as_array().expect("tracks")), vec!["Abbey One"]);

        for uri in ["/api/v1/me/music/playlists/pl-private", "/api/v1/me/music/playlists/pl-nope"] {
            let (status, body) = get(&env.state, &env.alice, uri).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
            assert_eq!(body, serde_json::json!({ "error": "not_found" }));
        }
        let (status, _) = get(&env.state, &env.mallory, "/api/v1/me/music/playlists/pl-mine").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "private playlist of alice");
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
    }

    #[test]
    fn home_ranking_with_fixed_now_gives_exact_order() {
        let lib = TempDir::new().expect("lib temp dir");
        let index = build_test_index(lib.path());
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
        data.plays.insert(ids.abbey_one.clone(), PlayStat { count: 5, last_ms: now - 70 * DAY });
        data.plays.insert(ids.alpha.clone(), PlayStat { count: 3, last_ms: now - 61 * DAY });
        data.plays.insert(ids.middle.clone(), PlayStat { count: 9, last_ms: now - 10 * DAY });
        data.starred.insert(ids.abbey_one.clone(), now - 90 * DAY);
        data.starred.insert(ids.abbey_two.clone(), now - 90 * DAY);
        data.starred.insert(ids.middle.clone(), now - 90 * DAY);

        let titles_of = |positions: &[usize]| -> Vec<String> {
            positions.iter().map(|position| index.tracks()[*position].title.to_string()).collect()
        };
        assert_eq!(titles_of(&quick_pick_indices(&view, &data, now)), vec!["Zulu Song", "Abbey One", "Alpha Song"]);
        let album_names = |positions: &[usize]| -> Vec<String> {
            positions.iter().map(|position| view.album_by_index(*position).expect("album").name.to_string()).collect()
        };
        assert_eq!(album_names(&listen_again_album_indices(&view, &data)), vec!["Zoo", "Abbey"]);
        assert_eq!(
            titles_of(&forgotten_favourite_indices(&view, &data, now)),
            vec!["Abbey One", "Alpha Song", "Abbey Two"],
            "starred and played enough, idle for 60 days; Middle was played 10 days ago"
        );
        assert_eq!(album_names(&recently_added_album_indices(&view)), vec!["Zoo", "Middle", "Abbey"]);
        // A play exactly at the 60 day cutoff counts as played
        // within the window and leaves the forgotten list.
        let mut at_cutoff = data.clone();
        at_cutoff.plays.insert(ids.abbey_two.clone(), PlayStat { count: 1, last_ms: now - 60 * DAY });
        assert_eq!(titles_of(&forgotten_favourite_indices(&view, &at_cutoff, now)), vec!["Abbey One", "Alpha Song"]);
    }
}
