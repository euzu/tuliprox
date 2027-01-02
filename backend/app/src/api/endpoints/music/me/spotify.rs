use super::{
    access::{
        bad_request, error_response, json_body, now_ms, read_projection, resolve_access, store_error_response,
        too_many_requests, CoverCtx, MusicAccess,
    },
    dto::track_dto,
};
use crate::api::{
    auth_middleware::ApiUserContext,
    model::{
        ensure_name_len, ensure_playlist_entries, ensure_playlist_room,
        music::import::{
            embed_url, parse_embed_page, parse_spotify_link, EmbedFetchError, HttpEmbedFetcher, ParseError,
            SpotifyEmbedFetcher, SpotifyTrack,
        },
        AppState, MusicView, PlaylistData, UserStateData, UserStateError,
    },
};
use axum::{
    extract::{rejection::JsonRejection, Extension, OriginalUri, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use shared::model::{
    MusicSpotifyImportRequestDto, MusicSpotifyImportResponseDto, MusicSpotifyMatchedDto, MusicSpotifyMissingDto,
};
use std::{sync::Arc, time::Instant};

/// Matches every source track against the visible catalog on a
/// blocking thread, in source order. The match index comes from
/// the view cache, so catalog and matching work never run on the
/// async executor and a repeat import reuses the built index.
/// Answers the matched catalog id per source track, if any.
#[allow(clippy::result_large_err)]
/// Builds the import DTOs from the blocking match answers, in
/// source order. A matched id that no longer resolves in the
/// view counts as missing, like the inline matcher did.
pub(super) fn spotify_matched_parts(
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
pub(super) async fn spotify_match_ids(
    view: Arc<MusicView>,
    tracks: Arc<[SpotifyTrack]>,
) -> Result<Vec<Option<String>>, Response> {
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
pub(super) enum SpotifyDestination {
    Bound { playlist_id: String, revision: u64, named: bool },
    Create,
}

/// The classification of the destination observed before the
/// fetch: a valid save plan, or a rejection the endpoint
/// answers before any fetch runs (a named id that is absent,
/// or carries another or no source).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SpotifyDestinationClass {
    Plan(SpotifyDestination),
    Reject,
}

pub(super) fn spotify_destination_class(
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
pub(super) async fn save_spotify_playlist(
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
pub(super) async fn post_spotify_import(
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
