//! Admin editing of music track metadata. Overrides live in the
//! metadata storage (see `MusicOverrideStore`); the track files
//! are never written. Reads need `library.read`, every write needs
//! `library.write`, and API (proxy) user tokens never pass: the
//! permission layers gate the routes and the handlers also refuse
//! API subjects. Saving an edit rebuilds the music index; the
//! per-target music sets pick the edits up at their next run.

use crate::api::{auth_middleware::VerifiedClaims, model::AppState};
use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use shared::model::{
    MusicBulkMetadataRequestDto, MusicBulkMetadataResultDto, MusicErrorDto, MusicTrackMetadataDto,
    MusicTrackMetadataSetDto,
};
use std::{
    collections::{HashMap, HashSet},
    path::Path as StdPath,
    sync::Arc,
};
use tuliprox_library::library::{
    apply_resolutions_to_entry, derive_music_names_for_path, derive_music_names_with_pattern, effective_metadata,
    load_folder_decisions, music_index::MusicCover, override_field_from_name, resolve_metadata_storage_path,
    sanitize_genres, sanitize_text, track_id, validate_cover_bytes, validate_track_or_disc, validate_year,
    DerivedMusicNames, MediaMetadata, MetadataCacheEntry, MetadataStorage, MusicOverrideStore, MusicScanDir,
    TrackMetadataOverride, TrackMetadataPatch, MAX_GENRES, MAX_TEXT_CHARS,
};

/// Largest accepted bulk edit id count.
pub const MAX_BULK_IDS: usize = 5000;

fn error_response(status: StatusCode, code: &str) -> Response {
    (status, Json(MusicErrorDto { error: code.to_string(), retry_after_secs: None })).into_response()
}

fn bad_request(code: &str) -> Response { error_response(StatusCode::BAD_REQUEST, code) }

fn not_found() -> Response { error_response(StatusCode::NOT_FOUND, "not_found") }

fn forbidden() -> Response { error_response(StatusCode::FORBIDDEN, "forbidden") }

fn internal_error() -> Response { error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal_error") }

/// Proxy (API) user tokens never edit metadata, even when a role
/// grants them the library permissions.
fn reject_api_subject(claims: Option<&axum::Extension<VerifiedClaims>>) -> Option<Response> {
    let rejected =
        claims.is_some_and(|verified| verified.0 .0.subject_id.as_ref().is_some_and(shared::model::UserId::is_api));
    rejected.then(forbidden)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
}

fn override_store(state: &AppState) -> MusicOverrideStore { state.music_override_store() }

fn metadata_storage(state: &AppState) -> MetadataStorage {
    let config = state.app_config.config.load_full();
    MetadataStorage::new(resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir))
}

/// Resolves track ids to file paths. The index is only a lookup
/// hint: a rescan can remove a catalog row while the published
/// index still lists the track, so every id is validated against
/// one streamed pass over the current catalog, which retains only
/// the requested ids. Only music entries resolve: an id of
/// another media kind stays unknown instead of writing an
/// override for it. A catalog that cannot be read resolves
/// nothing, so a mutation never acts on unproven rows.
async fn resolve_track_paths(state: &AppState, ids: &[&str]) -> Vec<Option<String>> {
    let mut resolved: Vec<Option<String>> = vec![None; ids.len()];
    if ids.is_empty() {
        return resolved;
    }
    let Ok(mut iter) = metadata_storage(state).entries_iter().await else {
        return resolved;
    };
    let mut remaining: HashSet<&str> = ids.iter().copied().collect();
    let mut by_id: HashMap<String, String> = HashMap::new();
    while !remaining.is_empty() {
        let Some(entry) = iter.next().await else { break };
        if !matches!(&entry.metadata, MediaMetadata::Music(_)) {
            continue;
        }
        let id = track_id(&entry.file_path);
        let id_ref: &str = &id;
        if remaining.remove(id_ref) {
            by_id.insert(id.to_string(), entry.file_path);
        }
    }
    for (position, id) in ids.iter().enumerate() {
        if let Some(path) = by_id.get(*id) {
            resolved[position] = Some(path.clone());
        }
    }
    resolved
}

/// Resolves one track id to its file path.
async fn resolve_track_path(state: &AppState, id: &str) -> Option<String> {
    resolve_track_paths(state, std::slice::from_ref(&id)).await.into_iter().next().flatten()
}

async fn load_entry(state: &AppState, path: &str) -> Option<MetadataCacheEntry> {
    let mut iter = metadata_storage(state).entries_iter().await.ok()?;
    while let Some(entry) = iter.next().await {
        if entry.file_path == path {
            return Some(entry);
        }
    }
    None
}

/// The music scan directories of the live config, in config order.
fn scan_dirs(state: &AppState) -> Vec<MusicScanDir> {
    let config = state.app_config.config.load_full();
    config.library.as_ref().map_or_else(Vec::new, |library| {
        library
            .scan_directories
            .iter()
            .filter(|dir| {
                dir.enabled
                    && matches!(
                        dir.content_type,
                        shared::model::LibraryContentType::Music | shared::model::LibraryContentType::Auto
                    )
            })
            .map(|dir| MusicScanDir {
                path: dir.path.clone(),
                name: dir.name.clone(),
                content_type: dir.content_type,
                recursive: dir.recursive,
                name_pattern: dir.name_pattern.clone(),
            })
            .collect()
    })
}

/// The names the file name derivation produces for one path: the
/// folders below its scan root plus the file name, with the scan
/// directory name pattern when one is set.
fn derived_names(state: &AppState, path: &str) -> DerivedMusicNames {
    let config = state.app_config.config.load_full();
    let file_name = StdPath::new(path).file_name().map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let Some(library) = config.library.as_ref() else {
        return derive_music_names_with_pattern(&[], &file_name, None);
    };
    let roots: Vec<(std::path::PathBuf, bool, String)> = library
        .scan_directories
        .iter()
        .filter(|dir| dir.enabled)
        .map(|dir| (std::path::PathBuf::from(&dir.path), dir.recursive, dir.name_pattern.clone()))
        .collect();
    derive_music_names_for_path(StdPath::new(path), &roots)
}

/// The cover layer of the stored entry before overrides: embedded
/// art (thumbnail hash or a cover path inside the thumbnails
/// directory) wins over a folder image; Deezer art only shows in
/// the index, so the caller checks it there.
fn stored_cover_source(entry: &MetadataCacheEntry) -> Option<&'static str> {
    if entry.thumbnail_hash.as_deref().is_some_and(|hash| !hash.trim().is_empty()) {
        return Some("embedded");
    }
    let MediaMetadata::Music(music) = &entry.metadata else { return None };
    let cover_path = music.cover_path.as_deref()?.trim();
    if cover_path.is_empty() {
        return None;
    }
    let in_thumbnails = StdPath::new(cover_path)
        .parent()
        .and_then(|parent| parent.file_name())
        .is_some_and(|name| name == "thumbnails");
    Some(if in_thumbnails { "embedded" } else { "folder" })
}

/// The effective metadata DTO of one track: folder resolutions
/// applied to the stored values, then the override on top, with
/// the layer of every field.
async fn effective_dto(
    state: &AppState,
    id: &str,
    entry: &MetadataCacheEntry,
    override_: Option<&TrackMetadataOverride>,
) -> Option<MusicTrackMetadataDto> {
    let config = state.app_config.config.load_full();
    let deezer_dir = resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir).join("deezer");
    let deezer_enabled = config.metadata_update.as_ref().is_some_and(|update| update.deezer.enabled);
    let folder_decisions = load_folder_decisions(&deezer_dir, deezer_enabled).await;
    let resolved = apply_resolutions_to_entry(entry, &scan_dirs(state), &folder_decisions);
    let MediaMetadata::Music(stored) = &resolved.metadata else { return None };
    let derived = derived_names(state, &entry.file_path);
    let effective = effective_metadata(stored, &derived, override_);
    let cover_source = if override_.is_some_and(|o| o.cover_file.as_ref().is_some_and(|f| !f.is_empty())) {
        Some("override".to_string())
    } else {
        match stored_cover_source(&resolved) {
            Some(source) => Some(source.to_string()),
            // A custom cover of the index is stale evidence here:
            // the live override above already answered for it, and
            // a cleared cover must not resurrect the override layer.
            None => match state.music_index.load().track(id).and_then(|track| track.cover.as_ref()) {
                Some(MusicCover::Deezer(_)) => Some("deezer".to_string()),
                Some(MusicCover::MusicBrainz(_)) => Some("musicbrainz".to_string()),
                Some(MusicCover::ArtistImage(_)) => Some("artist_images".to_string()),
                _ => None,
            },
        }
    };
    Some(MusicTrackMetadataDto {
        id: id.to_string(),
        title: effective.title,
        title_source: effective.title_source.to_string(),
        artist: effective.artist,
        artist_source: effective.artist_source.to_string(),
        album_artist: effective.album_artist,
        album_artist_source: effective.album_artist_source.to_string(),
        album: effective.album,
        album_source: effective.album_source.to_string(),
        genres: effective.genres,
        genre_source: effective.genre_source.to_string(),
        year: effective.year,
        year_source: effective.year_source.to_string(),
        track: effective.track,
        track_source: effective.track_source.to_string(),
        disc: effective.disc,
        disc_source: effective.disc_source.to_string(),
        cover_url: None,
        cover_source,
        has_custom_cover: override_.is_some_and(|o| o.cover_file.as_ref().is_some_and(|f| !f.is_empty())),
    })
}

fn sanitize_patch_fields(patch: &mut TrackMetadataPatch) -> Result<(), &'static str> {
    if let Some(Some(value)) = &patch.title {
        patch.title = Some(Some(sanitize_text(value, MAX_TEXT_CHARS)?));
    }
    if let Some(Some(value)) = &patch.artist {
        patch.artist = Some(Some(sanitize_text(value, MAX_TEXT_CHARS)?));
    }
    if let Some(Some(value)) = &patch.album_artist {
        patch.album_artist = Some(Some(sanitize_text(value, MAX_TEXT_CHARS)?));
    }
    if let Some(Some(value)) = &patch.album {
        patch.album = Some(Some(sanitize_text(value, MAX_TEXT_CHARS)?));
    }
    if let Some(Some(values)) = &patch.genres {
        patch.genres = Some(Some(sanitize_genres(values)?));
    }
    if let Some(Some(year)) = patch.year {
        validate_year(year)?;
    }
    if let Some(Some(track)) = patch.track {
        validate_track_or_disc("track", track)?;
    }
    if let Some(Some(disc)) = patch.disc {
        validate_track_or_disc("disc", disc)?;
    }
    Ok(())
}

fn patch_from_set(dto: &MusicTrackMetadataSetDto) -> TrackMetadataPatch {
    TrackMetadataPatch {
        title: dto.title.clone(),
        artist: dto.artist.clone(),
        album_artist: dto.album_artist.clone(),
        album: dto.album.clone(),
        genres: dto.genres.clone(),
        year: dto.year,
        track: dto.track,
        disc: dto.disc,
        cover_file: None,
    }
}

/// `GET /tracks/{id}/metadata`: effective values with their layer.
async fn get_track_metadata(
    State(state): State<Arc<AppState>>,
    claims: Option<axum::Extension<VerifiedClaims>>,
    Path(id): Path<String>,
) -> Response {
    if let Some(rejected) = reject_api_subject(claims.as_ref()) {
        return rejected;
    }
    let Some(path) = resolve_track_path(&state, &id).await else { return not_found() };
    let Some(entry) = load_entry(&state, &path).await else { return not_found() };
    let override_ = match override_store(&state).get(&path).await {
        Ok(override_) => override_,
        Err(err) => {
            log::error!("music override load failed: {err}");
            return internal_error();
        }
    };
    match effective_dto(&state, &id, &entry, override_.as_ref()).await {
        Some(dto) => Json(dto).into_response(),
        None => not_found(),
    }
}

/// `PUT /tracks/{id}/metadata`: set or clear override fields. An
/// explicit `null` clears the override of that field.
async fn put_track_metadata(
    State(state): State<Arc<AppState>>,
    claims: Option<axum::Extension<VerifiedClaims>>,
    Path(id): Path<String>,
    Json(dto): Json<MusicTrackMetadataSetDto>,
) -> Response {
    if let Some(rejected) = reject_api_subject(claims.as_ref()) {
        return rejected;
    }
    let Some(path) = resolve_track_path(&state, &id).await else { return not_found() };
    // Load the validated catalog row before the write: the
    // response is built from this row, so a rescan landing during
    // the save cannot turn a committed edit into a 404.
    let Some(entry) = load_entry(&state, &path).await else { return not_found() };
    let mut field_edits = patch_from_set(&dto);
    if let Err(code) = sanitize_patch_fields(&mut field_edits) {
        return bad_request(code);
    }
    let stored = match override_store(&state).apply(&path, &field_edits, now_ms()).await {
        Ok(stored) => stored,
        Err(err) => {
            log::error!("music override save failed: {err}");
            return internal_error();
        }
    };
    state.spawn_music_index_rebuild();
    match effective_dto(&state, &id, &entry, stored.as_ref()).await {
        Some(dto) => Json(dto).into_response(),
        None => not_found(),
    }
}

/// `POST /tracks/metadata/bulk`: one atomic edit of many tracks.
/// Every id and value validates before anything is written, so an
/// invalid batch applies nothing.
async fn post_bulk_metadata(
    State(state): State<Arc<AppState>>,
    claims: Option<axum::Extension<VerifiedClaims>>,
    Json(request): Json<MusicBulkMetadataRequestDto>,
) -> Response {
    if let Some(rejected) = reject_api_subject(claims.as_ref()) {
        return rejected;
    }
    if request.ids.is_empty() {
        return bad_request("empty_ids");
    }
    if request.ids.len() > MAX_BULK_IDS {
        return bad_request("too_many_ids");
    }
    let mut clear_fields = Vec::new();
    for name in &request.clear {
        match override_field_from_name(name) {
            Some(field) => clear_fields.push(field),
            None => return bad_request("unknown_field"),
        }
    }
    if request.set.genres.as_ref().is_some_and(|genres| genres.len() > MAX_GENRES) {
        return bad_request("too_many_genres");
    }
    let mut patch = TrackMetadataPatch {
        title: request.set.title.clone().map(Some),
        artist: request.set.artist.clone().map(Some),
        album_artist: request.set.album_artist.clone().map(Some),
        album: request.set.album.clone().map(Some),
        genres: request.set.genres.clone().map(Some),
        year: request.set.year.map(Some),
        track: request.set.track.map(Some),
        disc: request.set.disc.map(Some),
        cover_file: None,
    };
    if let Err(code) = sanitize_patch_fields(&mut patch) {
        return bad_request(code);
    }
    let patch = TrackMetadataPatch::from_bulk_set_and_clear(&patch, &clear_fields);
    let id_refs: Vec<&str> = request.ids.iter().map(String::as_str).collect();
    let mut paths: Vec<String> = Vec::with_capacity(request.ids.len());
    for file_path in resolve_track_paths(&state, &id_refs).await {
        match file_path {
            Some(file_path) => paths.push(file_path),
            None => return bad_request("unknown_track_id"),
        }
    }
    let mut seen_paths: HashSet<String> = HashSet::new();
    paths.retain(|path| seen_paths.insert(path.clone()));
    match override_store(&state).apply_bulk(&paths, &patch, request.renumber_by_filename, now_ms()).await {
        Ok(updated) => {
            state.spawn_music_index_rebuild();
            Json(MusicBulkMetadataResultDto { updated }).into_response()
        }
        Err(err) => {
            log::error!("music bulk override save failed: {err}");
            internal_error()
        }
    }
}

/// Cover file name of one upload: the content hash with the image
/// extension, so every track of a bulk upload shares one file.
fn cover_file_name(bytes: &[u8], extension: &str) -> String { format!("{}.{extension}", blake3::hash(bytes).to_hex()) }

/// Multipart upload error as a response: an over-limit body answers
/// `413 cover_too_large` like an oversized cover file does.
fn multipart_error_response(err: &axum::extract::multipart::MultipartError) -> Response {
    if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
        error_response(StatusCode::PAYLOAD_TOO_LARGE, "cover_too_large")
    } else {
        bad_request("invalid_multipart")
    }
}

/// Reads one multipart cover upload: the file bytes and every `id`
/// text field (the bulk route carries its ids in the form). The id
/// count stops at `MAX_BULK_IDS` while parsing, so an oversized id
/// field never allocates past the accepted batch size.
#[allow(clippy::result_large_err)]
async fn read_cover_upload(multipart: &mut axum::extract::Multipart) -> Result<(Vec<String>, Vec<u8>), Response> {
    let mut ids: Vec<String> = Vec::new();
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(field) = multipart.next_field().await.map_err(|err| multipart_error_response(&err))? {
        let name = field.name().unwrap_or_default().to_string();
        let is_file = field.file_name().is_some() || name == "file" || name == "cover";
        let data = field.bytes().await.map_err(|err| multipart_error_response(&err))?;
        if is_file && bytes.is_empty() {
            bytes = data.to_vec();
        } else if name == "id" || name == "ids" {
            // An id field that is not valid UTF-8 invalidates the
            // whole selection: dropping it would silently apply
            // the cover to a subset of the requested tracks.
            let Ok(text) = std::str::from_utf8(&data) else {
                return Err(bad_request("invalid_id"));
            };
            for id in text.split(',').map(str::trim).filter(|id| !id.is_empty()) {
                ids.push(id.to_string());
                if ids.len() > MAX_BULK_IDS {
                    return Err(bad_request("too_many_ids"));
                }
            }
        }
    }
    Ok((ids, bytes))
}

/// Stores one validated cover image on every resolved path and
/// points their overrides at the stored files. The bytes were
/// checked by magic number (JPEG or PNG, at most 5 MiB) before
/// this runs; the stored file keeps the sniffed extension and is
/// named by content hash, so a bulk upload writes one shared file.
#[allow(clippy::result_large_err)]
async fn apply_cover_to_paths(
    state: &AppState,
    targets: &[(String, String)],
    extension: &str,
    bytes: &[u8],
) -> Result<usize, Response> {
    let file_name = cover_file_name(bytes, extension);
    let assignments: Vec<(String, String)> =
        targets.iter().map(|(_, path)| (path.clone(), file_name.clone())).collect();
    if let Err(err) = override_store(state).set_cover_files(&assignments, bytes, now_ms()).await {
        log::error!("custom cover store failed: {err}");
        return Err(internal_error());
    }
    Ok(targets.len())
}

/// Resolves cover target ids to (id, path) pairs or the exact
/// error response for the batch.
#[allow(clippy::result_large_err)]
async fn resolve_cover_targets(state: &AppState, ids: &[String]) -> Result<Vec<(String, String)>, Response> {
    if ids.is_empty() {
        return Err(bad_request("empty_ids"));
    }
    if ids.len() > MAX_BULK_IDS {
        return Err(bad_request("too_many_ids"));
    }
    let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let resolved = resolve_track_paths(state, &id_refs).await;
    let mut targets = Vec::with_capacity(ids.len());
    let mut seen: HashSet<&str> = HashSet::new();
    for (id, path) in ids.iter().zip(resolved) {
        if !seen.insert(id.as_str()) {
            continue;
        }
        match path {
            Some(path) => targets.push((id.clone(), path)),
            None => return Err(bad_request("unknown_track_id")),
        }
    }
    Ok(targets)
}

/// `PUT /tracks/{id}/cover`: upload a custom cover for one track.
async fn put_track_cover(
    State(state): State<Arc<AppState>>,
    claims: Option<axum::Extension<VerifiedClaims>>,
    Path(id): Path<String>,
    mut multipart: axum::extract::Multipart,
) -> Response {
    if let Some(rejected) = reject_api_subject(claims.as_ref()) {
        return rejected;
    }
    let (_, bytes) = match read_cover_upload(&mut multipart).await {
        Ok(upload) => upload,
        Err(response) => return response,
    };
    let extension = match validate_cover_bytes(&bytes) {
        Ok(extension) => extension,
        Err(code) => {
            return if code == "cover_too_large" {
                error_response(StatusCode::PAYLOAD_TOO_LARGE, code)
            } else {
                bad_request(code)
            }
        }
    };
    let targets = match resolve_cover_targets(&state, &[id]).await {
        Ok(targets) => targets,
        Err(response) => return response,
    };
    match apply_cover_to_paths(&state, &targets, extension, &bytes).await {
        Ok(updated) => {
            state.spawn_music_index_rebuild();
            Json(MusicBulkMetadataResultDto { updated }).into_response()
        }
        Err(response) => {
            // Cover files written before a failed commit stay
            // unreferenced; the rebuild sweep retires them.
            state.spawn_music_index_rebuild();
            response
        }
    }
}

/// `PUT /tracks/cover`: upload one cover image for many tracks.
/// The form carries the file plus one `id` field per track.
async fn put_bulk_cover(
    State(state): State<Arc<AppState>>,
    claims: Option<axum::Extension<VerifiedClaims>>,
    mut multipart: axum::extract::Multipart,
) -> Response {
    if let Some(rejected) = reject_api_subject(claims.as_ref()) {
        return rejected;
    }
    let (ids, bytes) = match read_cover_upload(&mut multipart).await {
        Ok(upload) => upload,
        Err(response) => return response,
    };
    let extension = match validate_cover_bytes(&bytes) {
        Ok(extension) => extension,
        Err(code) => {
            return if code == "cover_too_large" {
                error_response(StatusCode::PAYLOAD_TOO_LARGE, code)
            } else {
                bad_request(code)
            }
        }
    };
    let targets = match resolve_cover_targets(&state, &ids).await {
        Ok(targets) => targets,
        Err(response) => return response,
    };
    match apply_cover_to_paths(&state, &targets, extension, &bytes).await {
        Ok(updated) => {
            state.spawn_music_index_rebuild();
            Json(MusicBulkMetadataResultDto { updated }).into_response()
        }
        Err(response) => {
            state.spawn_music_index_rebuild();
            response
        }
    }
}

/// Clears the custom cover of every resolved path and removes the
/// stored cover files.
#[allow(clippy::result_large_err)]
async fn clear_covers(state: &AppState, targets: &[(String, String)]) -> Result<usize, Response> {
    let paths: Vec<String> = targets.iter().map(|(_, path)| path.clone()).collect();
    override_store(state).clear_cover_files(&paths, now_ms()).await.map_err(|_| internal_error())
}

/// `DELETE /tracks/{id}/cover`: remove the custom cover of one track.
async fn delete_track_cover(
    State(state): State<Arc<AppState>>,
    claims: Option<axum::Extension<VerifiedClaims>>,
    Path(id): Path<String>,
) -> Response {
    if let Some(rejected) = reject_api_subject(claims.as_ref()) {
        return rejected;
    }
    let targets = match resolve_cover_targets(&state, &[id]).await {
        Ok(targets) => targets,
        Err(response) => return response,
    };
    match clear_covers(&state, &targets).await {
        Ok(updated) => {
            state.spawn_music_index_rebuild();
            Json(MusicBulkMetadataResultDto { updated }).into_response()
        }
        Err(response) => response,
    }
}

/// `DELETE /tracks/cover?id=..&id=..`: remove custom covers of many
/// tracks.
async fn delete_bulk_cover(
    State(state): State<Arc<AppState>>,
    claims: Option<axum::Extension<VerifiedClaims>>,
    Query(pairs): Query<Vec<(String, String)>>,
) -> Response {
    if let Some(rejected) = reject_api_subject(claims.as_ref()) {
        return rejected;
    }
    let ids: Vec<String> = pairs.into_iter().filter(|(key, _)| key == "id").map(|(_, value)| value).collect();
    let targets = match resolve_cover_targets(&state, &ids).await {
        Ok(targets) => targets,
        Err(response) => return response,
    };
    match clear_covers(&state, &targets).await {
        Ok(updated) => {
            state.spawn_music_index_rebuild();
            Json(MusicBulkMetadataResultDto { updated }).into_response()
        }
        Err(response) => response,
    }
}

/// Cache header of the admin metadata answers: they are per-user
/// admin data and never share a cache with another caller.
async fn private_no_store(mut response: Response) -> Response {
    let headers = response.headers_mut();
    if !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    }
    response
}

fn metadata_read_router() -> axum::Router<Arc<AppState>> {
    axum::Router::new()
        .route("/tracks/{id}/metadata", axum::routing::get(get_track_metadata))
        .layer(axum::middleware::map_response(private_no_store))
}

fn metadata_write_router() -> axum::Router<Arc<AppState>> {
    axum::Router::new()
        .route("/tracks/{id}/metadata", axum::routing::put(put_track_metadata))
        .route("/tracks/metadata/bulk", axum::routing::post(post_bulk_metadata))
        .route("/tracks/{id}/cover", axum::routing::put(put_track_cover).delete(delete_track_cover))
        .route(
            "/tracks/cover",
            axum::routing::put(put_bulk_cover)
                .delete(delete_bulk_cover)
                .layer(axum::extract::DefaultBodyLimit::max(6 * 1024 * 1024)),
        )
        .layer(axum::extract::DefaultBodyLimit::max(6 * 1024 * 1024))
        .layer(axum::middleware::map_response(private_no_store))
}

/// Registers the metadata routes under `/music/admin` without an
/// auth layer, for the setup with web authentication off.
pub fn music_metadata_api_register(router: axum::Router<Arc<AppState>>) -> axum::Router<Arc<AppState>> {
    router.nest("/music/admin", metadata_read_router().merge(metadata_write_router()))
}

/// Registers the metadata routes under `/music/admin` behind the
/// library permissions: reads need `library.read`, writes need
/// `library.write`.
pub fn music_metadata_api_register_with_permissions(app_state: &Arc<AppState>) -> axum::Router<Arc<AppState>> {
    use crate::api::auth_middleware::permission_layer;
    use shared::model::permission::Permission;
    axum::Router::new().nest(
        "/music/admin",
        metadata_read_router()
            .layer(permission_layer!(app_state, Permission::LibraryRead))
            .merge(metadata_write_router().layer(permission_layer!(app_state, Permission::LibraryWrite)))
            .layer(axum::middleware::map_response(private_no_store)),
    )
}

#[cfg(test)]
#[allow(clippy::too_many_lines)]
mod tests {
    use super::*;
    use crate::{
        api::model::create_test_app_state,
        model::{
            ApiProxyConfig, Config, LibraryConfig, LibraryMetadataConfig, LibraryPlaylistConfig, LibraryScanDirectory,
        },
    };
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
    };
    use shared::model::{
        permission::Permission, ApiProxyConfigDto, LibraryContentType, ProxyUserCredentialsDto, TargetUserDto, UserId,
        WebAuthConfigDto, WebUiConfigDto,
    };
    use std::net::SocketAddr;
    use tempfile::TempDir;
    use tower::ServiceExt;
    use tuliprox_library::library::{
        music_index::{MusicIndex, MusicScanDir},
        MediaMetadata, MusicMetadata,
    };

    struct Env {
        state: Arc<AppState>,
        _storage: TempDir,
        _lib: TempDir,
        one: String,
        two: String,
        plain: String,
        paths: std::collections::HashMap<String, String>,
        lib_path: String,
    }

    fn music_entry(path: &str, music: MusicMetadata) -> MetadataCacheEntry {
        MetadataCacheEntry {
            uuid: format!("uuid-{}", track_id(path)),
            file_path: path.to_string(),
            file_size: 100,
            file_modified: 1,
            metadata: MediaMetadata::Music(music),
            thumbnail_hash: None,
            thumbnail_mtime: None,
        }
    }

    fn tagged(title: &str, genre: &str, year: u32, track: u32) -> MusicMetadata {
        MusicMetadata {
            title: title.to_string(),
            artist: "Tag Artist".to_string(),
            album_artist: Some("Tag Album Artist".to_string()),
            album: "Tag Album".to_string(),
            genre: Some(genre.to_string()),
            genres: vec![genre.to_string()],
            year: Some(year),
            track: Some(track),
            disc: Some(1),
            title_tagged: true,
            artist_tagged: true,
            album_artist_tagged: true,
            album_tagged: true,
            year_tagged: true,
            track_tagged: true,
            disc_tagged: true,
            suffix: "mp3".to_string(),
            content_type: "audio/mpeg".to_string(),
            ..MusicMetadata::default()
        }
    }

    async fn setup_env() -> Env {
        let storage = TempDir::new().expect("storage temp dir");
        let lib = TempDir::new().expect("lib temp dir");
        let lib_path = lib.path().to_string_lossy().into_owned();
        let web_auth_dto = WebAuthConfigDto {
            enabled: true,
            issuer: "test".to_string(),
            secret: "test-secret".to_string(),
            ..Default::default()
        };
        let web_ui_dto =
            WebUiConfigDto { enabled: true, auth: Some(web_auth_dto), user_ui_enabled: true, ..Default::default() };
        let mut config = Config {
            storage_dir: storage.path().to_string_lossy().into_owned(),
            web_ui: Some((&web_ui_dto).into()),
            library: Some(LibraryConfig {
                enabled: true,
                scan_directories: vec![LibraryScanDirectory {
                    enabled: true,
                    path: lib_path.clone(),
                    content_type: LibraryContentType::Music,
                    recursive: true,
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
            ..Config::default()
        };
        config.backup_dir = Some(storage.path().join("backup").to_string_lossy().into_owned());
        let state = create_test_app_state(config);
        let dto = ApiProxyConfigDto {
            user: vec![TargetUserDto {
                target: "main".to_string(),
                credentials: vec![ProxyUserCredentialsDto {
                    username: "alice".to_string(),
                    password: "pass".to_string(),
                    ui_enabled: true,
                    music_id: Some("alice-id".to_string()),
                    player_features: Some(shared::model::PlayerFeaturesDto { music: Some(true), ..Default::default() }),
                    ..ProxyUserCredentialsDto::default()
                }],
            }],
            ..ApiProxyConfigDto::default()
        };
        let mut api_proxy = ApiProxyConfig::from(&dto);
        for target_user in &mut api_proxy.user {
            for credentials in &mut target_user.credentials {
                Arc::make_mut(credentials).resolve_plan(&std::collections::HashMap::new());
            }
        }
        state.app_config.set_api_proxy(api_proxy).expect("api proxy stays valid");

        let one_path = format!("{lib_path}/Band/Album/01 - One.mp3");
        let two_path = format!("{lib_path}/Band/Album/02 - Two.mp3");
        let plain_path = format!("{lib_path}/Other/Plain.mp3");
        let entries = vec![
            music_entry(&one_path, tagged("Tag One", "Rock", 1999, 3)),
            music_entry(&two_path, tagged("Tag Two", "Pop", 2000, 4)),
            music_entry(
                &plain_path,
                MusicMetadata {
                    title: "Plain".to_string(),
                    artist: "Unknown Artist".to_string(),
                    album: "Other".to_string(),
                    suffix: "mp3".to_string(),
                    content_type: "audio/mpeg".to_string(),
                    ..MusicMetadata::default()
                },
            ),
        ];
        let storage_backend = metadata_storage(&state);
        storage_backend.initialize().await.expect("storage initializes");
        for entry in &entries {
            storage_backend.store(entry).await.expect("catalog entry stores");
        }
        let scan_dirs = vec![MusicScanDir {
            path: lib_path.clone(),
            name: String::new(),
            content_type: LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        }];
        let index = MusicIndex::build(&entries, &scan_dirs, "");
        let generation = state.music_index.begin_rebuild();
        assert!(state.music_index.publish(generation, index), "index publishes");
        let mut paths = std::collections::HashMap::new();
        for path in [&one_path, &two_path, &plain_path] {
            paths.insert(track_id(path).to_string(), path.clone());
        }
        Env {
            one: track_id(&one_path).to_string(),
            two: track_id(&two_path).to_string(),
            plain: track_id(&plain_path).to_string(),
            state,
            _storage: storage,
            _lib: lib,
            paths,
            lib_path,
        }
    }

    fn web_auth(state: &AppState) -> tuliprox_core::model::WebAuthConfig {
        state.app_config.config.load().web_ui.as_ref().expect("web ui").auth.as_ref().expect("web auth").clone()
    }

    fn token(state: &AppState, permission: Permission) -> String {
        crate::auth::create_jwt_web_user(&web_auth(state), "editor", permission.into(), 0, UserId::from("web:editor"))
            .expect("jwt")
    }

    fn api_subject_token(state: &AppState, permission: Permission) -> String {
        crate::auth::create_jwt_web_user(&web_auth(state), "alice", permission.into(), 0, UserId::api("alice"))
            .expect("jwt")
    }

    fn router(state: &Arc<AppState>) -> axum::Router {
        axum::Router::new()
            .nest("/api/v1", music_metadata_api_register_with_permissions(state))
            .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
            .with_state(Arc::clone(state))
    }

    async fn call(
        state: &Arc<AppState>,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Body,
        content_type: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header("Authorization", format!("Bearer {token}"));
        }
        if let Some(content_type) = content_type {
            builder = builder.header("Content-Type", content_type);
        }
        let request = builder.body(body).expect("request builds");
        let response = router(state).oneshot(request).await.expect("router answers");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 10_000_000).await.expect("body reads");
        let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, value)
    }

    async fn call_headers(
        state: &Arc<AppState>,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Body,
        content_type: Option<&str>,
    ) -> (StatusCode, axum::http::HeaderMap, serde_json::Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header("Authorization", format!("Bearer {token}"));
        }
        if let Some(content_type) = content_type {
            builder = builder.header("Content-Type", content_type);
        }
        let request = builder.body(body).expect("request builds");
        let response = router(state).oneshot(request).await.expect("router answers");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), 10_000_000).await.expect("body reads");
        let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, headers, value)
    }

    fn json_body(value: &serde_json::Value) -> Body { Body::from(value.to_string()) }

    fn multipart_body(fields: &[(&str, &[u8], Option<&str>)]) -> (Body, String) {
        let boundary = "music-metadata-test-boundary";
        let mut body: Vec<u8> = Vec::new();
        for (name, data, filename) in fields {
            body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            match filename {
                Some(filename) => body.extend_from_slice(
                    format!("Content-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes(),
                ),
                None => body.extend_from_slice(
                    format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
                ),
            }
            body.extend_from_slice(data);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        (Body::from(body), format!("multipart/form-data; boundary={boundary}"))
    }

    // A structurally complete 1x1 PNG: signature, IHDR, IDAT, IEND.
    fn test_png() -> Vec<u8> {
        vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00,
            0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00,
            0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D,
            0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ]
    }

    // A minimal JFIF image: SOI, APP0 header, EOI.
    fn test_jpeg() -> Vec<u8> { vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0xFF, 0xD9] }

    #[tokio::test]
    async fn metadata_rbac_matrix_rejects_every_write_without_library_write() {
        let env = setup_env().await;
        let reader = token(&env.state, Permission::LibraryRead);
        let writer = token(&env.state, Permission::LibraryWrite);
        let epg_only = token(&env.state, Permission::EpgRead);
        let meta = format!("/api/v1/music/admin/tracks/{}/metadata", env.one);
        let bulk = "/api/v1/music/admin/tracks/metadata/bulk".to_string();
        let put_body = serde_json::json!({ "title": "Edited" });
        let bulk_body = serde_json::json!({ "ids": [env.one], "set": { "genre": "Jazz" }, "clear": [] });

        for (method, uri) in [("GET", meta.as_str()), ("PUT", meta.as_str())] {
            let (status, _) = call(&env.state, method, uri, None, Body::empty(), None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "no session {method} {uri}");
        }
        let (status, _) = call(&env.state, "POST", &bulk, None, Body::empty(), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "no session bulk");
        let (status, _) = call(
            &env.state,
            "PUT",
            &format!("/api/v1/music/admin/tracks/{}/cover", env.one),
            None,
            Body::empty(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "no session cover");

        let (status, body) = call(&env.state, "GET", &meta, Some(&reader), Body::empty(), None).await;
        assert_eq!(status, StatusCode::OK, "library.read reads: {body}");
        assert_eq!(body["title"], "Tag One");

        let (status, _) = call(&env.state, "GET", &meta, Some(&epg_only), Body::empty(), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "epg.read alone cannot read metadata");

        for (method, uri, body_value) in
            [("PUT", meta.as_str(), put_body.clone()), ("POST", bulk.as_str(), bulk_body.clone())]
        {
            let (status, _) =
                call(&env.state, method, uri, Some(&reader), json_body(&body_value), Some("application/json")).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "library.read cannot write {method} {uri}");
        }
        let (body_bytes, content_type) = multipart_body(&[("file", &test_jpeg(), Some("c.jpg"))]);
        let (status, _) = call(
            &env.state,
            "PUT",
            &format!("/api/v1/music/admin/tracks/{}/cover", env.one),
            Some(&reader),
            body_bytes,
            Some(&content_type),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "library.read cannot upload a cover");
        let (status, _) = call(
            &env.state,
            "DELETE",
            &format!("/api/v1/music/admin/tracks/{}/cover", env.one),
            Some(&reader),
            Body::empty(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "library.read cannot delete a cover");

        // A proxy (API) subject never passes, even with the write
        // permission in its token.
        let api_writer = api_subject_token(&env.state, Permission::LibraryWrite);
        let api_reader = api_subject_token(&env.state, Permission::LibraryRead);
        let (status, _) = call(&env.state, "GET", &meta, Some(&api_reader), Body::empty(), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "proxy user token cannot read metadata");
        let (status, _) =
            call(&env.state, "PUT", &meta, Some(&api_writer), json_body(&put_body), Some("application/json")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "proxy user token cannot write metadata");
        let proxy_token =
            crate::auth::create_jwt_api_user(&web_auth(&env.state), "alice", UserId::api("alice")).expect("api jwt");
        let (status, _) = call(&env.state, "GET", &meta, Some(&proxy_token), Body::empty(), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "proxy user jwt reads nothing");
        let (status, _) =
            call(&env.state, "PUT", &meta, Some(&proxy_token), json_body(&put_body), Some("application/json")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "proxy user jwt writes nothing");

        // Subsonic credentials are not web JWTs and never pass.
        let (status, _) = call(&env.state, "GET", &meta, Some("subsonic-token-123"), Body::empty(), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "subsonic style token rejected");

        let (status, body) =
            call(&env.state, "PUT", &meta, Some(&writer), json_body(&put_body), Some("application/json")).await;
        assert_eq!(status, StatusCode::OK, "library.write writes: {body}");
        assert_eq!(body["title"], "Edited");
        assert_eq!(body["title_source"], "override");
    }

    #[tokio::test]
    async fn get_reports_tag_derived_and_override_sources_then_clear_restores() {
        let env = setup_env().await;
        let reader = token(&env.state, Permission::LibraryRead);
        let writer = token(&env.state, Permission::LibraryWrite);

        let (status, body) = call(
            &env.state,
            "GET",
            &format!("/api/v1/music/admin/tracks/{}/metadata", env.one),
            Some(&reader),
            Body::empty(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["title"], "Tag One");
        assert_eq!(body["title_source"], "tag");
        assert_eq!(body["artist_source"], "tag");
        assert_eq!(body["album_artist_source"], "tag");
        assert_eq!(body["genres"], serde_json::json!(["Rock"]));
        assert_eq!(body["genre_source"], "tag");
        assert_eq!(body["year"], 1999);
        assert_eq!(body["has_custom_cover"], false);

        let (status, body) = call(
            &env.state,
            "GET",
            &format!("/api/v1/music/admin/tracks/{}/metadata", env.plain),
            Some(&reader),
            Body::empty(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["title"], "Plain");
        assert_eq!(body["title_source"], "derived");
        assert_eq!(body["artist_source"], "derived");
        assert_eq!(body["album_source"], "derived");
        assert_eq!(body["genres"], serde_json::json!([]));

        let edit = serde_json::json!({ "title": "Override One", "genres": ["Jazz", "Live"], "year": 2010 });
        let (status, body) = call(
            &env.state,
            "PUT",
            &format!("/api/v1/music/admin/tracks/{}/metadata", env.one),
            Some(&writer),
            json_body(&edit),
            Some("application/json"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["title"], "Override One");
        assert_eq!(body["title_source"], "override");
        assert_eq!(body["genres"], serde_json::json!(["Jazz", "Live"]));
        assert_eq!(body["genre_source"], "override");
        assert_eq!(body["year"], 2010);
        assert_eq!(body["year_source"], "override");
        assert_eq!(body["artist_source"], "tag");

        // An explicit null clears the override; the tag shows again.
        let clear = serde_json::json!({ "title": null, "genres": null, "year": null });
        let (status, body) = call(
            &env.state,
            "PUT",
            &format!("/api/v1/music/admin/tracks/{}/metadata", env.one),
            Some(&writer),
            json_body(&clear),
            Some("application/json"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["title"], "Tag One");
        assert_eq!(body["title_source"], "tag");
        assert_eq!(body["genres"], serde_json::json!(["Rock"]));
        assert_eq!(body["year"], 1999);

        let (status, body) = call(
            &env.state,
            "GET",
            "/api/v1/music/admin/tracks/tr-0000000000000000/metadata",
            Some(&reader),
            Body::empty(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "not_found");
    }

    #[tokio::test]
    async fn bulk_is_atomic_and_reports_the_exact_error() {
        let env = setup_env().await;
        let writer = token(&env.state, Permission::LibraryWrite);
        let reader = token(&env.state, Permission::LibraryRead);
        let (status, _) = call(
            &env.state,
            "PUT",
            &format!("/api/v1/music/admin/tracks/{}/metadata", env.one),
            Some(&writer),
            json_body(&serde_json::json!({ "album": "Kept Album" })),
            Some("application/json"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let bad_batch = serde_json::json!({
            "ids": [env.one, "tr-0000000000000000"],
            "set": { "album": "Must Not Land", "genre": "Jazz" },
            "clear": []
        });
        let (status, body) = call(
            &env.state,
            "POST",
            "/api/v1/music/admin/tracks/metadata/bulk",
            Some(&writer),
            json_body(&bad_batch),
            Some("application/json"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "unknown_track_id");

        let (status, body) = call(
            &env.state,
            "GET",
            &format!("/api/v1/music/admin/tracks/{}/metadata", env.one),
            Some(&reader),
            Body::empty(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["album"], "Kept Album", "the failed batch applied nothing");
        assert_eq!(body["genres"], serde_json::json!(["Rock"]));

        let renumber = serde_json::json!({
            "ids": [env.two, env.one],
            "set": {},
            "clear": ["genre"],
            "renumber_by_filename": true
        });
        let (status, body) = call(
            &env.state,
            "POST",
            "/api/v1/music/admin/tracks/metadata/bulk",
            Some(&writer),
            json_body(&renumber),
            Some("application/json"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["updated"], 2);
        let (_, one) = call(
            &env.state,
            "GET",
            &format!("/api/v1/music/admin/tracks/{}/metadata", env.one),
            Some(&reader),
            Body::empty(),
            None,
        )
        .await;
        let (_, two) = call(
            &env.state,
            "GET",
            &format!("/api/v1/music/admin/tracks/{}/metadata", env.two),
            Some(&reader),
            Body::empty(),
            None,
        )
        .await;
        assert_eq!(one["track"], 1, "01 - One.mp3 sorts first");
        assert_eq!(two["track"], 2, "02 - Two.mp3 sorts second");
        assert_eq!(
            one["genres"],
            serde_json::json!(["Rock"]),
            "bulk clear of the genre override reveals the tag again"
        );
        assert_eq!(one["track_source"], "override");
    }

    #[tokio::test]
    async fn validation_errors_are_exact() {
        let env = setup_env().await;
        let writer = token(&env.state, Permission::LibraryWrite);
        let uri = format!("/api/v1/music/admin/tracks/{}/metadata", env.one);
        for (body_value, code) in [
            (serde_json::json!({ "year": 999 }), "invalid_year"),
            (serde_json::json!({ "year": 10000 }), "invalid_year"),
            (serde_json::json!({ "track": 0 }), "invalid_track"),
            (serde_json::json!({ "disc": 0 }), "invalid_disc"),
            (serde_json::json!({ "title": "x".repeat(501) }), "field_too_long"),
            (serde_json::json!({ "title": "   " }), "invalid_value"),
            (serde_json::json!({ "genres": [""] }), "invalid_genre"),
        ] {
            let (status, body) =
                call(&env.state, "PUT", &uri, Some(&writer), json_body(&body_value), Some("application/json")).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body_value}: {body}");
            assert_eq!(body["error"], code, "{body_value}");
        }
        let (status, body) = call(
            &env.state,
            "POST",
            "/api/v1/music/admin/tracks/metadata/bulk",
            Some(&writer),
            json_body(&serde_json::json!({ "ids": [env.one], "set": {}, "clear": ["nonsense"] })),
            Some("application/json"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "unknown_field");

        let many: Vec<String> = (0..5001).map(|i| format!("tr-{i:016}")).collect();
        let (status, body) = call(
            &env.state,
            "POST",
            "/api/v1/music/admin/tracks/metadata/bulk",
            Some(&writer),
            json_body(&serde_json::json!({ "ids": many, "set": {}, "clear": [] })),
            Some("application/json"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "too_many_ids");
    }

    #[tokio::test]
    async fn cover_upload_validates_type_and_size_and_wins_over_stored_art() {
        let env = setup_env().await;
        let writer = token(&env.state, Permission::LibraryWrite);
        let reader = token(&env.state, Permission::LibraryRead);
        let cover_uri = format!("/api/v1/music/admin/tracks/{}/cover", env.one);

        let (body, content_type) = multipart_body(&[("file", b"plain text bytes", Some("note.txt"))]);
        let (status, body_value) = call(&env.state, "PUT", &cover_uri, Some(&writer), body, Some(&content_type)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body_value}");
        assert_eq!(body_value["error"], "invalid_cover_type");

        let mut oversized = vec![0_u8; 5 * 1024 * 1024 + 1];
        oversized[0] = 0xFF;
        oversized[1] = 0xD8;
        oversized[2] = 0xFF;
        let (body, content_type) = multipart_body(&[("file", &oversized, Some("big.jpg"))]);
        let (status, body_value) = call(&env.state, "PUT", &cover_uri, Some(&writer), body, Some(&content_type)).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body_value}");
        assert_eq!(body_value["error"], "cover_too_large");

        let png = test_png();
        let (body, content_type) = multipart_body(&[("file", &png, Some("cover.png"))]);
        let (status, body_value) = call(&env.state, "PUT", &cover_uri, Some(&writer), body, Some(&content_type)).await;
        assert_eq!(status, StatusCode::OK, "{body_value}");
        assert_eq!(body_value["updated"], 1);

        let store = override_store(&env.state);
        let path = env.paths[&env.one].clone();
        let stored = store.get(&path).await.expect("load").expect("override stored");
        assert_eq!(stored.cover_file.as_deref(), Some(format!("{}.png", blake3::hash(&png).to_hex()).as_str()));
        assert!(store.cover_path(stored.cover_file.as_deref().expect("cover file")).exists(), "cover file stored");

        let (_, body) = call(
            &env.state,
            "GET",
            &format!("/api/v1/music/admin/tracks/{}/metadata", env.one),
            Some(&reader),
            Body::empty(),
            None,
        )
        .await;
        assert_eq!(body["cover_source"], "override");
        assert_eq!(body["has_custom_cover"], true);

        let (status, body) = call(&env.state, "DELETE", &cover_uri, Some(&writer), Body::empty(), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["updated"], 1);
        let (_, body) = call(
            &env.state,
            "GET",
            &format!("/api/v1/music/admin/tracks/{}/metadata", env.one),
            Some(&reader),
            Body::empty(),
            None,
        )
        .await;
        assert_eq!(body["has_custom_cover"], false);
        assert_eq!(body["cover_source"], serde_json::Value::Null);

        // Bulk cover upload for many ids in one form.
        let one_id = env.one.as_bytes();
        let two_id = env.two.as_bytes();
        let (body, content_type) =
            multipart_body(&[("id", one_id, None), ("id", two_id, None), ("file", &test_jpeg(), Some("c.jpg"))]);
        let (status, body) =
            call(&env.state, "PUT", "/api/v1/music/admin/tracks/cover", Some(&writer), body, Some(&content_type)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["updated"], 2);
        let (status, body) = call(
            &env.state,
            "DELETE",
            &format!("/api/v1/music/admin/tracks/cover?id={}&id={}", env.one, env.two),
            Some(&writer),
            Body::empty(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["updated"], 2);
    }

    #[tokio::test]
    async fn bulk_cover_upload_stores_one_shared_file() {
        let env = setup_env().await;
        let writer = token(&env.state, Permission::LibraryWrite);
        let jpeg = test_jpeg();
        let (body, content_type) = multipart_body(&[
            ("id", env.one.as_bytes(), None),
            ("id", env.two.as_bytes(), None),
            ("file", &jpeg, Some("c.jpg")),
        ]);
        let (status, body) =
            call(&env.state, "PUT", "/api/v1/music/admin/tracks/cover", Some(&writer), body, Some(&content_type)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["updated"], 2);
        let expected = format!("{}.jpg", blake3::hash(&jpeg).to_hex());
        let store = override_store(&env.state);
        for id in [&env.one, &env.two] {
            let stored = store.get(&env.paths[id]).await.expect("load").expect("override stored for the track");
            assert_eq!(stored.cover_file.as_deref(), Some(expected.as_str()), "track {id}");
        }
        let mut files: Vec<String> = Vec::new();
        let mut entries = tokio::fs::read_dir(store.covers_dir()).await.expect("covers dir lists");
        while let Some(entry) = entries.next_entry().await.expect("covers entry reads") {
            if entry.file_type().await.expect("file type").is_file() {
                files.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
        assert_eq!(files, [expected], "one shared cover file for the whole bulk upload");
    }

    #[tokio::test]
    async fn cover_upload_over_body_limit_answers_cover_too_large() {
        let env = setup_env().await;
        let writer = token(&env.state, Permission::LibraryWrite);
        let mut oversized = vec![0_u8; 6 * 1024 * 1024 + 1024];
        oversized[0] = 0xFF;
        oversized[1] = 0xD8;
        oversized[2] = 0xFF;
        let (body, content_type) = multipart_body(&[("file", &oversized, Some("big.jpg"))]);
        let uri = format!("/api/v1/music/admin/tracks/{}/cover", env.one);
        let (status, body) = call(&env.state, "PUT", &uri, Some(&writer), body, Some(&content_type)).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
        assert_eq!(body["error"], "cover_too_large");

        let (body, content_type) =
            multipart_body(&[("id", env.one.as_bytes(), None), ("file", &oversized, Some("big.jpg"))]);
        let (status, body) =
            call(&env.state, "PUT", "/api/v1/music/admin/tracks/cover", Some(&writer), body, Some(&content_type)).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
        assert_eq!(body["error"], "cover_too_large");
    }

    #[tokio::test]
    async fn cover_upload_with_too_many_ids_field_answers_too_many_ids() {
        let env = setup_env().await;
        let writer = token(&env.state, Permission::LibraryWrite);
        let ids: Vec<String> = (0..=MAX_BULK_IDS).map(|index| format!("tr-{index}")).collect();
        let png = test_png();
        let (body, content_type) =
            multipart_body(&[("ids", ids.join(",").as_bytes(), None), ("file", &png, Some("cover.png"))]);
        let uri = format!("/api/v1/music/admin/tracks/{}/cover", env.one);
        let (status, body) = call(&env.state, "PUT", &uri, Some(&writer), body, Some(&content_type)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "too_many_ids");
    }

    #[tokio::test]
    async fn metadata_responses_carry_private_no_store() {
        let env = setup_env().await;
        let reader = token(&env.state, Permission::LibraryRead);
        let writer = token(&env.state, Permission::LibraryWrite);
        let uri = format!("/api/v1/music/admin/tracks/{}/metadata", env.one);
        let (status, headers, body) = call_headers(&env.state, "GET", &uri, Some(&reader), Body::empty(), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(headers.get("cache-control").and_then(|value| value.to_str().ok()), Some("private, no-store"));

        let (status, headers, body) = call_headers(
            &env.state,
            "PUT",
            &uri,
            Some(&writer),
            json_body(&serde_json::json!({ "title": "Renamed" })),
            Some("application/json"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(headers.get("cache-control").and_then(|value| value.to_str().ok()), Some("private, no-store"));
    }

    #[tokio::test]
    async fn metadata_permission_rejections_carry_private_no_store() {
        let env = setup_env().await;
        let uri = format!("/api/v1/music/admin/tracks/{}/metadata", env.one);
        let (status, headers, _) = call_headers(&env.state, "GET", &uri, None, Body::empty(), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            headers.get("cache-control").and_then(|value| value.to_str().ok()),
            Some("private, no-store"),
            "an unauthenticated rejection must not be shared-cacheable"
        );

        let denied = token(&env.state, Permission::PlaylistRead);
        let (status, headers, _) = call_headers(&env.state, "GET", &uri, Some(&denied), Body::empty(), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            headers.get("cache-control").and_then(|value| value.to_str().ok()),
            Some("private, no-store"),
            "a permission rejection must not be shared-cacheable"
        );

        let writer_uri = format!("/api/v1/music/admin/tracks/{}/metadata", env.one);
        let (status, headers, _) = call_headers(
            &env.state,
            "PUT",
            &writer_uri,
            Some(&denied),
            json_body(&serde_json::json!({ "title": "Renamed" })),
            Some("application/json"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            headers.get("cache-control").and_then(|value| value.to_str().ok()),
            Some("private, no-store"),
            "a write permission rejection must not be shared-cacheable"
        );
    }

    #[tokio::test]
    async fn metadata_fallback_resolves_tracks_missing_from_the_index() {
        let env = setup_env().await;
        let generation = env.state.music_index.begin_rebuild();
        assert!(env.state.music_index.publish(generation, MusicIndex::empty()), "empty index publishes");
        let reader = token(&env.state, Permission::LibraryRead);
        let writer = token(&env.state, Permission::LibraryWrite);
        let (status, body) = call(
            &env.state,
            "GET",
            &format!("/api/v1/music/admin/tracks/{}/metadata", env.one),
            Some(&reader),
            Body::empty(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["title"], "Tag One");

        let (status, body) = call(
            &env.state,
            "GET",
            "/api/v1/music/admin/tracks/tr-0000000000000000/metadata",
            Some(&reader),
            Body::empty(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "not_found");

        let (status, body) = call(
            &env.state,
            "POST",
            "/api/v1/music/admin/tracks/metadata/bulk",
            Some(&writer),
            json_body(&serde_json::json!({ "ids": ["tr-0000000000000000"], "set": {}, "clear": [] })),
            Some("application/json"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "unknown_track_id");
    }

    #[tokio::test]
    async fn rescan_keeps_overrides() {
        let env = setup_env().await;
        let writer = token(&env.state, Permission::LibraryWrite);
        let path = env.paths[&env.one].clone();
        let (status, _) = call(
            &env.state,
            "PUT",
            &format!("/api/v1/music/admin/tracks/{}/metadata", env.one),
            Some(&writer),
            json_body(&serde_json::json!({ "genres": ["Jazz"] })),
            Some("application/json"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // A rescan rewrites the catalog entry from the file tags;
        // the override file stays untouched and still applies.
        let backend = metadata_storage(&env.state);
        backend.store(&music_entry(&path, tagged("Tag One", "Rock", 1999, 3))).await.expect("rescan stores");

        let store = override_store(&env.state);
        let overrides = store.load_best_effort().await;
        let entry = backend.load_all_best_effort().await.expect("catalog loads");
        let lib_path = env.lib_path.clone();
        let scan_dirs = vec![MusicScanDir {
            path: lib_path,
            name: String::new(),
            content_type: LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        }];
        let index = MusicIndex::build_with_deezer_and_overrides(
            &entry,
            &scan_dirs,
            "",
            &tuliprox_library::library::DeezerArtwork::default(),
            &overrides,
        );
        let track = index.track(&env.one).expect("track in index");
        let genre_names: Vec<String> = track.genre_ids.iter().map(|id| index.genres()[*id].name.to_string()).collect();
        assert_eq!(genre_names, vec!["Jazz".to_string()]);
    }

    #[tokio::test]
    async fn replacing_cover_extension_removes_superseded_file() {
        let env = setup_env().await;
        let writer = token(&env.state, Permission::LibraryWrite);
        let cover_uri = format!("/api/v1/music/admin/tracks/{}/cover", env.one);
        let png = test_png();
        let (body, content_type) = multipart_body(&[("file", &png, Some("cover.png"))]);
        let (status, body) = call(&env.state, "PUT", &cover_uri, Some(&writer), body, Some(&content_type)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let store = override_store(&env.state);
        let png_path = store.cover_path(&cover_file_name(&png, "png"));
        assert!(png_path.exists(), "png cover stored");

        let jpg = test_jpeg();
        let (body, content_type) = multipart_body(&[("file", &jpg, Some("cover.jpg"))]);
        let (status, body) = call(&env.state, "PUT", &cover_uri, Some(&writer), body, Some(&content_type)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let stored = store.get(&env.paths[&env.one]).await.expect("load").expect("override stored");
        assert_eq!(stored.cover_file.as_deref(), Some(cover_file_name(&jpg, "jpg").as_str()));
        assert!(store.cover_path(&cover_file_name(&jpg, "jpg")).exists(), "jpg cover stored");
        // The superseded file retires after the spawned rebuild
        // publishes the replacement cover.
        for _ in 0..500 {
            if !png_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!png_path.exists(), "superseded png cover removed");
    }

    #[tokio::test]
    async fn bulk_clear_cover_deletes_cover_files() {
        let env = setup_env().await;
        let writer = token(&env.state, Permission::LibraryWrite);
        let cover_uri = format!("/api/v1/music/admin/tracks/{}/cover", env.one);
        let png = test_png();
        let (body, content_type) = multipart_body(&[("file", &png, Some("cover.png"))]);
        let (status, body) = call(&env.state, "PUT", &cover_uri, Some(&writer), body, Some(&content_type)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let store = override_store(&env.state);
        let cover_path = store.cover_path(&cover_file_name(&png, "png"));
        assert!(cover_path.exists(), "png cover stored");

        let (status, body) = call(
            &env.state,
            "POST",
            "/api/v1/music/admin/tracks/metadata/bulk",
            Some(&writer),
            json_body(&serde_json::json!({ "ids": [env.one], "set": {}, "clear": ["cover"] })),
            Some("application/json"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["updated"], 1);
        // The cleared file retires after the spawned rebuild
        // publishes the index without it.
        for _ in 0..500 {
            if !cover_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!cover_path.exists(), "bulk clear removed the cover file");
        let stored = store.get(&env.paths[&env.one]).await.expect("load");
        assert!(stored.as_ref().is_none_or(|entry| entry.cover_file.is_none()), "override cover cleared: {stored:?}");
    }

    #[tokio::test]
    async fn non_music_track_id_is_never_resolved_or_overridden() {
        let env = setup_env().await;
        let writer = token(&env.state, Permission::LibraryWrite);
        let reader = token(&env.state, Permission::LibraryRead);
        let movie_path = format!("{}/Band/Movie.mp4", env.lib_path);
        let movie_id = track_id(&movie_path).to_string();
        let backend = metadata_storage(&env.state);
        backend
            .store(&MetadataCacheEntry {
                uuid: format!("uuid-{movie_id}"),
                file_path: movie_path.clone(),
                file_size: 100,
                file_modified: 1,
                metadata: MediaMetadata::Movie(tuliprox_library::library::MovieMetadata {
                    title: "A Movie".to_string(),
                    ..Default::default()
                }),
                thumbnail_hash: None,
                thumbnail_mtime: None,
            })
            .await
            .expect("movie entry stores");

        let (status, _) = call(
            &env.state,
            "GET",
            &format!("/api/v1/music/admin/tracks/{movie_id}/metadata"),
            Some(&reader),
            Body::empty(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "movie metadata answers 404");

        let (status, _) = call(
            &env.state,
            "PUT",
            &format!("/api/v1/music/admin/tracks/{movie_id}/metadata"),
            Some(&writer),
            json_body(&serde_json::json!({ "title": "Edited" })),
            Some("application/json"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "movie metadata edit answers 404");
        let stored = override_store(&env.state).get(&movie_path).await.expect("load");
        assert!(stored.is_none(), "no override may be written for a movie entry: {stored:?}");

        let (status, body) = call(
            &env.state,
            "POST",
            "/api/v1/music/admin/tracks/metadata/bulk",
            Some(&writer),
            json_body(&serde_json::json!({ "ids": [movie_id], "set": { "title": "Edited" }, "clear": [] })),
            Some("application/json"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "unknown_track_id");
        let stored = override_store(&env.state).get(&movie_path).await.expect("load");
        assert!(stored.is_none(), "bulk edit wrote no override for a movie entry: {stored:?}");
    }

    #[tokio::test]
    async fn cover_source_ignores_stale_index_custom_cover_after_clear() {
        let env = setup_env().await;
        let writer = token(&env.state, Permission::LibraryWrite);
        let reader = token(&env.state, Permission::LibraryRead);
        let cover_uri = format!("/api/v1/music/admin/tracks/{}/cover", env.one);
        let png = test_png();
        let (body, content_type) = multipart_body(&[("file", &png, Some("cover.png"))]);
        let (status, body) = call(&env.state, "PUT", &cover_uri, Some(&writer), body, Some(&content_type)).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Publish an index built from the live override: the track
        // carries the custom cover layer.
        let backend = metadata_storage(&env.state);
        let entries = backend.load_all_best_effort().await.expect("catalog loads");
        let overrides = override_store(&env.state).load_best_effort().await;
        let scan_dirs = vec![MusicScanDir {
            path: env.lib_path.clone(),
            name: String::new(),
            content_type: shared::model::LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        }];
        let index = MusicIndex::build_with_deezer_and_overrides(
            &entries,
            &scan_dirs,
            "",
            &tuliprox_library::library::DeezerArtwork::default(),
            &overrides,
        );
        let track = index.track(&env.one).expect("track in index");
        assert!(
            matches!(track.cover, Some(tuliprox_library::library::music_index::MusicCover::Custom(_))),
            "index built from the live override carries a custom cover: {:?}",
            track.cover
        );
        let generation = env.state.music_index.begin_rebuild();
        assert!(env.state.music_index.publish(generation, index), "index publishes");

        // Clear the override without a rebuild: the index layer is
        // stale evidence and must not resurrect the override source.
        let patch = TrackMetadataPatch { cover_file: Some(None), ..Default::default() };
        override_store(&env.state).apply(&env.paths[&env.one], &patch, now_ms()).await.expect("cover cleared");

        let (status, body) = call(
            &env.state,
            "GET",
            &format!("/api/v1/music/admin/tracks/{}/metadata", env.one),
            Some(&reader),
            Body::empty(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["has_custom_cover"], false);
        assert_eq!(body["cover_source"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn stale_index_hit_is_rejected_before_any_override_write() {
        let env = setup_env().await;
        let writer = token(&env.state, Permission::LibraryWrite);
        // The index still lists a track the catalog no longer holds:
        // a rescan removed the row but no rebuild published yet.
        let ghost_path = format!("{}/Band/Album/99 - Ghost.mp3", env.lib_path);
        let ghost_entry = music_entry(&ghost_path, tagged("Ghost", "Rock", 2001, 99));
        let scan_dirs = vec![MusicScanDir {
            path: env.lib_path.clone(),
            name: String::new(),
            content_type: LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        }];
        let ghost_id = track_id(&ghost_path).to_string();
        let index = MusicIndex::build(&[ghost_entry], &scan_dirs, "");
        assert!(index.track(&ghost_id).is_some(), "ghost track is in the stale index");
        let generation = env.state.music_index.begin_rebuild();
        assert!(env.state.music_index.publish(generation, index), "stale index publishes");

        let (status, body) = call(
            &env.state,
            "PUT",
            &format!("/api/v1/music/admin/tracks/{ghost_id}/metadata"),
            Some(&writer),
            json_body(&serde_json::json!({ "title": "Edited Ghost" })),
            Some("application/json"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "stale single PUT answers 404: {body}");
        let stored = override_store(&env.state).get(&ghost_path).await.expect("override load");
        assert!(stored.is_none(), "stale single PUT must not write an override");

        let (status, body) = call(
            &env.state,
            "POST",
            "/api/v1/music/admin/tracks/metadata/bulk",
            Some(&writer),
            json_body(&serde_json::json!({ "ids": [ghost_id], "set": { "title": "Edited Ghost" }, "clear": [] })),
            Some("application/json"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "stale bulk PUT answers 400: {body}");
        assert_eq!(body["error"], "unknown_track_id");
        let stored = override_store(&env.state).get(&ghost_path).await.expect("override load");
        assert!(stored.is_none(), "stale bulk PUT must not write an override");
    }

    #[tokio::test]
    async fn cover_upload_with_invalid_utf8_id_field_answers_bad_request_without_writing() {
        let env = setup_env().await;
        let writer = token(&env.state, Permission::LibraryWrite);
        let jpeg = test_jpeg();
        let (body, content_type) = multipart_body(&[
            ("id", env.one.as_bytes(), None),
            ("id", &[0xFF, 0xFE], None),
            ("file", &jpeg, Some("c.jpg")),
        ]);
        let (status, body) =
            call(&env.state, "PUT", "/api/v1/music/admin/tracks/cover", Some(&writer), body, Some(&content_type)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "invalid utf-8 id answers 400: {body}");
        assert_eq!(body["error"], "invalid_id");
        let stored = override_store(&env.state).get(&env.paths[&env.one]).await.expect("override load");
        assert!(
            stored.is_none_or(|override_| override_.cover_file.is_none()),
            "no cover is written for a malformed selection"
        );
    }
}
