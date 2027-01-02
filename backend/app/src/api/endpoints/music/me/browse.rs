use super::{
    super::subsonic::{
        browsing::{user_album_list_page, UserAlbumList},
        lyrics::{embedded_lyrics, sidecar_lrc},
    },
    access::{
        admin_issuer_name, admin_read_access, bad_request, encode_path_segment, encode_query_value, not_found, now_ms,
        page_of, parse_albums_paging, parse_paging, parse_seed, parse_sort, read_access_projection, user_read_access,
        CoverCtx, MusicReadAccess, Params, DAY_MS, FORGOTTEN_CAP, HOME_GENRES_CAP, LISTEN_AGAIN_CAP, QUICK_PICKS_CAP,
        RECENTLY_ADDED_CAP,
    },
    dto::{album_dto, artist_dto, genre_dto, track_dto, track_dtos},
};
use crate::{
    api::{
        api_utils::{object_array_section, object_header_field, stream_json_or_bin_object_response},
        auth_middleware::ApiUserContext,
        endpoints::extract_accept_header::ExtractAcceptHeader,
        model::{AppState, MusicView, UserStateData},
    },
    auth::{create_bound_access_token, music_stream_ttl_secs},
};
use axum::{
    extract::{Extension, OriginalUri, Path, Query, State},
    response::{IntoResponse, Response},
    Json,
};
use shared::model::{
    MusicAlbumDetailDto, MusicAlbumDto, MusicArtistDetailDto, MusicArtistDto, MusicGenreDetailDto, MusicGenreDto,
    MusicHomeDto, MusicLyricsDto, MusicLyricsLineDto, MusicSearchDto, MusicStreamUrlDto, MusicTrackDto,
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tuliprox_library::library::music_index::{AlbumListQuery, AlbumListType, MusicGenre, SearchQuery};

/// Quick picks: each counted play weighs `0.5^(age_days/14)`, so a
/// play loses half its weight every two weeks. Tracks that are no
/// longer visible never rank. Ties break by the latest play, then
/// by title and id, so the order is stable for a fixed `now_ms`.
/// Only the play history is indexed, never the whole catalog.
#[allow(clippy::cast_precision_loss)]
pub(super) fn quick_pick_ids(view: &MusicView, data: &UserStateData, now_ms: i64) -> Vec<std::sync::Arc<str>> {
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
pub(super) fn listen_again_album_indices(view: &MusicView, data: &UserStateData) -> Vec<usize> {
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
pub(super) fn forgotten_favourite_ids(view: &MusicView, data: &UserStateData, now_ms: i64) -> Vec<std::sync::Arc<str>> {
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
pub(super) fn home_dto(view: &MusicView, data: &UserStateData, now_ms: i64, ctx: &CoverCtx) -> MusicHomeDto {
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

pub(super) async fn home_response(state: &Arc<AppState>, access: &MusicReadAccess, accept: Option<String>) -> Response {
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

pub(super) async fn get_home(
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

pub(super) async fn admin_get_home(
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

pub(super) async fn albums_response(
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

pub(super) async fn get_albums(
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

pub(super) async fn admin_get_albums(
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

pub(super) async fn album_response(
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

pub(super) async fn get_album(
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

pub(super) async fn admin_get_album(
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

pub(super) async fn artists_response(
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
pub(super) fn top_track_ids(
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
pub(super) fn top_tracks_revision(scored: &[(std::sync::Arc<str>, u64, i64, String)]) -> u64 {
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

pub(super) async fn get_artists(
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

pub(super) async fn admin_get_artists(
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

pub(super) async fn artist_response(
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

pub(super) async fn get_artist(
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

pub(super) async fn admin_get_artist(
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

pub(super) async fn songs_response(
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

pub(super) async fn get_songs(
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

pub(super) async fn admin_get_songs(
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

pub(super) fn genres_response(access: &MusicReadAccess, params: &Params, accept: Option<&str>) -> Response {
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

pub(super) async fn get_genres(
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

pub(super) async fn admin_get_genres(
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

pub(super) async fn genre_response(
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

pub(super) async fn get_genre(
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

pub(super) async fn admin_get_genre(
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

pub(super) async fn search_response(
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

pub(super) async fn get_search(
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

pub(super) async fn admin_get_search(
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

pub(super) async fn lyrics_response(state: &Arc<AppState>, access: &MusicReadAccess, track_id: &str) -> Response {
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

pub(super) async fn get_lyrics(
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

pub(super) async fn admin_get_lyrics(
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

/// Bound stream URL of one visible track. The token binds the
/// access subject and the track id for the track duration plus
/// 1800 seconds, clamped like the player expects; `format` and
/// `max_bitrate` pass through into the URL unchanged.
pub(super) fn stream_url_response(state: &AppState, access: &MusicReadAccess, id: &str, params: &Params) -> Response {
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

pub(super) async fn get_stream_url(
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

pub(super) async fn admin_get_stream_url(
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
