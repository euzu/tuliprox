use super::{
    super::subsonic::user::{delete_playlist as ss_delete_playlist, playlist_owner},
    access::{
        admin_issuer_name, admin_read_access, bad_request, error_response, forbidden, json_body, jwt_subsonic_request,
        music_not_available, not_found, now_ms, page_of, parse_paging, read_projection, resolve_access,
        store_error_response, subsonic_error_response, subsonic_params, CoverCtx, MusicAccess, Params, DEFAULT_LIMIT,
        MAX_LIMIT, MAX_OPS_PER_BATCH, MAX_RETAINED_PLAYLIST_SOURCE_IDS,
    },
    browse::top_track_ids,
    dto::{playlist_dto_from_header, playlist_summary, track_dtos},
};
use crate::api::{
    api_utils::{object_array_section, object_header_field, stream_json_or_bin_object_response, ObjectHeaderField},
    auth_middleware::ApiUserContext,
    endpoints::extract_accept_header::ExtractAcceptHeader,
    model::{
        ensure_comment_len, ensure_name_len, ensure_playlist_entries, ensure_playlist_room, AppState, MusicView,
        PlaylistData, UserStateData, UserStateError, MAX_PLAYLIST_ENTRIES,
    },
};
use axum::{
    extract::{rejection::JsonRejection, Extension, OriginalUri, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use shared::model::{
    MusicPlaylistCreateRequestDto, MusicPlaylistDto, MusicPlaylistOp, MusicPlaylistOpsRequestDto, MusicTrackDto,
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tuliprox_library::library::music_index::MusicTrack;

/// The playlist page of the admin API. The admin read access owns
/// no playlists, so the page is empty unless the target view ever
/// gains shared ones.
pub(super) async fn admin_get_playlists(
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

pub(super) async fn admin_get_playlist(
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
pub(super) type PlaylistSummary = (usize, u64, Option<String>);

/// One listed playlist: its owner and its header, read without
/// walking its entries.
pub(super) type PlaylistListingEntry = (String, crate::api::model::PlaylistHeaderInfo);

/// Lightweight headers first, summaries only for the page: own
/// headers come from the epoch read, other owners contribute
/// public headers read under their own locks, and unloaded
/// owners from the shared disk listing. The page build
/// rechecks each item and computes its summary from that same
/// read, so off-page entries are never walked. With `own_only`
/// only the caller's playlists list.
#[allow(clippy::result_large_err)]
pub(super) async fn playlist_listing(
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
pub(super) fn playlist_page_entry(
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
pub(super) async fn playlist_page_dto(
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
pub(super) fn eligible_playlist_ids(data: &UserStateData, wanted: &HashSet<String>, own: bool) -> HashSet<String> {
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
pub(super) fn playlist_page_from_eligible(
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
pub(super) async fn playlist_eligibility_flags(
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

pub(super) async fn get_playlists(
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
pub(super) fn parse_playlist_paging(params: &Params) -> Result<(usize, usize), Response> {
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
pub(super) fn playlist_header_fields(playlist: &MusicPlaylistDto) -> Vec<ObjectHeaderField> {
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
pub(super) fn stream_playlist_detail(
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

pub(super) async fn get_playlist(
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

/// Answers one failed own-playlist commit: another owner means the
/// caller may not change the playlist (403), no owner means the
/// playlist does not exist (404).
pub(super) async fn playlist_not_owned_response(state: &Arc<AppState>, id: &str, err: UserStateError) -> Response {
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

pub(super) async fn post_playlist(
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
pub(super) fn visible_stored_indices(entries: &[String], view: &MusicView) -> Vec<usize> {
    entries.iter().enumerate().filter(|(_, track_id)| view.track_visible(track_id)).map(|(index, _)| index).collect()
}

/// Applies one playlist edit to a working copy. The caller
/// commits the copy only when every edit applied and the entry
/// limit holds, so a rejected batch changes nothing. Source
/// appends arrive resolved to track ids; the handler expands
/// them before this point.
pub(super) fn apply_playlist_op(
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
pub(super) async fn expand_source_ids(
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
pub(super) async fn resolve_playlist_source_ops(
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
pub(super) type PlaylistBatchAnswer = (crate::api::model::PlaylistHeaderInfo, (usize, u64, Option<String>));

/// Applies one resolved playlist batch on the stored record.
/// One entry backup plus the header scalars are the restore
/// point, so a rejected batch keeps the old name, public flag
/// and entries without cloning the whole playlist twice.
#[allow(clippy::result_large_err)]
pub(super) fn apply_playlist_batch(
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

pub(super) async fn post_playlist_ops(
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

pub(super) async fn delete_playlist(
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
