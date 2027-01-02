use super::{
    access::{
        bad_request, capture_position_version, captured_position_version, error_response, json_body, not_found, now_ms,
        queue_conflict_response, read_projection, resolve_access, store_error_response, CoverCtx, MusicAccess, Params,
        MAX_OPS_PER_BATCH, MAX_RETAINED_SOURCE_IDS,
    },
    dto::track_dto,
    playlists::expand_source_ids,
};
use crate::api::{
    api_utils::{object_array_section, object_header_field, stream_json_or_bin_object_response},
    auth_middleware::ApiUserContext,
    endpoints::extract_accept_header::ExtractAcceptHeader,
    model::{
        ensure_queue_entries, seeded_shuffle, AppState, MusicView, QueueData, UserStateError, MAX_PLAY_QUEUE_ENTRIES,
    },
};
use axum::{
    extract::{rejection::JsonRejection, OriginalUri, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use shared::model::{
    MusicQueueEntryDto, MusicQueueOp, MusicQueueOpsRequestDto, MusicQueueOpsResponseDto, MusicQueuePositionRequestDto,
    MusicQueuePositionResponseDto, MusicQueueSourceDto,
};
use std::{collections::HashMap, sync::Arc};

/// Parses the queue paging parameters: `offset` (default 0),
/// `limit` (default 100, maximum 500) and `around=current` for
/// the page that holds the current entry.
#[allow(clippy::result_large_err)]
pub(super) fn parse_queue_paging(params: &Params) -> Result<(usize, usize, bool), Response> {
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
pub(super) type QueuePage = (usize, Option<usize>, usize, Vec<(u64, std::sync::Arc<str>)>);

/// First pass counts the visible entries and locates the current
/// one without keeping them; second pass collects only the page.
pub(super) fn queue_page(
    view: &MusicView,
    queue: &QueueData,
    offset: usize,
    limit: usize,
    around_current: bool,
) -> QueuePage {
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

pub(super) async fn get_queue(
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

pub(super) async fn put_queue_position(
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
pub(super) fn apply_queue_op(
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
pub(super) type SourceExpansionCache = HashMap<(String, String), (Arc<Vec<String>>, usize)>;

pub(super) enum ResolvedQueueOp {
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
pub(super) async fn shared_source_expansion(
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
pub(super) fn materialize_expansion(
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
pub(super) async fn resolve_queue_source_ops(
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
pub(super) fn apply_source_queue_op(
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

pub(super) async fn post_queue_ops(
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
