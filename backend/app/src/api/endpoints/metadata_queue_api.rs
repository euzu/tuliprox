//! `/api/v1/metadata-queue`: the metadata work queue, its statistics and
//! runtime pauses.
//!
//! * `GET  /metadata-queue`          one page of entries plus the statistics
//! * `POST /metadata-queue/count`    how many entries a selector covers
//! * `POST /metadata-queue/delete`   remove entries by ids or by filter
//! * `POST /metadata-queue/ignore`   remove entries and suppress re-enqueue
//! * `POST /metadata-queue/pause`    pause or resume globally, per type or per input
//!
//! Listing, statistics and counting take `PlaylistRead`; every action
//! takes `PlaylistWrite`. Entry ids are opaque strings. Responses carry
//! `Cache-Control: private, no-store`.

use crate::api::{auth_middleware::permission_layer, model::AppState};
use axum::{
    extract::{Query, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Serialize;
use shared::model::{
    EventMessage, MetadataQueueActionResultDto, MetadataQueueCountResponseDto, MetadataQueueCountsDto,
    MetadataQueueEntryDto, MetadataQueueFilterDto, MetadataQueueKindCountDto, MetadataQueueKindDto,
    MetadataQueueListQueryParamsDto, MetadataQueueListResponseDto, MetadataQueuePauseDto, MetadataQueuePauseRequestDto,
    MetadataQueuePauseScopeDto, MetadataQueueRegexTargetDto, MetadataQueueSelectorDto, MetadataQueueStatsDto,
    PageRequestDto, PagedResponseDto, Permission,
};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;
use tuliprox_metadata::manager::{
    stream_key_digest, MetadataUpdateManager, QueueEntryId, QueueEntryKey, QueueEntryView, QueueFilter,
    QueuePageRequest, QueuePauseView, QueueRegexTarget, QueueStatsView, QueueTaskKind, QueueViewError, TaskKey,
};

const QUEUE_CACHE_CONTROL: &str = "private, no-store";

/// Shortest gap between two queue change events on the bus.
const METADATA_QUEUE_EVENT_INTERVAL: Duration = Duration::from_secs(1);

fn kind_dto(kind: QueueTaskKind) -> MetadataQueueKindDto {
    match kind {
        QueueTaskKind::ResolveVod => MetadataQueueKindDto::ResolveVod,
        QueueTaskKind::ResolveSeries => MetadataQueueKindDto::ResolveSeries,
        QueueTaskKind::ProbeLive => MetadataQueueKindDto::ProbeLive,
        QueueTaskKind::ProbeVod => MetadataQueueKindDto::ProbeVod,
        QueueTaskKind::ProbeSeries => MetadataQueueKindDto::ProbeSeries,
        QueueTaskKind::Sampling => MetadataQueueKindDto::Sampling,
    }
}

fn kind_from_dto(kind: MetadataQueueKindDto) -> QueueTaskKind {
    match kind {
        MetadataQueueKindDto::ResolveVod => QueueTaskKind::ResolveVod,
        MetadataQueueKindDto::ResolveSeries => QueueTaskKind::ResolveSeries,
        MetadataQueueKindDto::ProbeLive => QueueTaskKind::ProbeLive,
        MetadataQueueKindDto::ProbeVod => QueueTaskKind::ProbeVod,
        MetadataQueueKindDto::ProbeSeries => QueueTaskKind::ProbeSeries,
        MetadataQueueKindDto::Sampling => QueueTaskKind::Sampling,
    }
}

fn target_from_dto(target: MetadataQueueRegexTargetDto) -> QueueRegexTarget {
    match target {
        MetadataQueueRegexTargetDto::Title => QueueRegexTarget::Title,
        MetadataQueueRegexTargetDto::Input => QueueRegexTarget::Input,
        MetadataQueueRegexTargetDto::Group => QueueRegexTarget::Group,
    }
}

fn filter_from_dto(filter: &MetadataQueueFilterDto) -> QueueFilter {
    QueueFilter {
        input_name: filter.input.clone().filter(|input| !input.is_empty()),
        kind: filter.entry_type.map(kind_from_dto),
        tmdb_only: filter.tmdb,
        regex_pattern: filter.regex.clone().filter(|pattern| !pattern.is_empty()),
        regex_target: target_from_dto(filter.regex_target),
    }
}

fn pause_dto(view: &QueuePauseView) -> MetadataQueuePauseDto {
    MetadataQueuePauseDto {
        global_paused: view.global_paused,
        paused_types: view.paused_kinds.iter().map(|kind| kind_dto(*kind)).collect(),
        paused_inputs: view.paused_inputs.clone(),
    }
}

fn kind_counts(by_kind: &[(QueueTaskKind, usize)]) -> Vec<MetadataQueueKindCountDto> {
    by_kind
        .iter()
        .map(|(kind, count)| MetadataQueueKindCountDto {
            entry_type: kind_dto(*kind),
            count: u64::try_from(*count).unwrap_or(u64::MAX),
        })
        .collect()
}

fn stats_dto(view: &QueueStatsView) -> MetadataQueueStatsDto {
    MetadataQueueStatsDto {
        pending_total: u64::try_from(view.pending_total).unwrap_or(u64::MAX),
        pending_by_kind: kind_counts(&view.pending_by_kind),
        pending_inputs: view.pending_inputs.clone(),
        processed_total: view.processed_total,
        failed_total: view.failed_total,
        rate_per_minute: view.rate_per_minute,
        errors_last_hour: view.errors_last_hour,
        oldest_pending_age_secs: view.oldest_pending_age_secs,
        pause: pause_dto(&view.pause),
    }
}

fn counts_dto(manager: &MetadataUpdateManager) -> MetadataQueueCountsDto {
    let view = manager.queue_stats();
    MetadataQueueCountsDto {
        pending_total: u64::try_from(view.pending_total).unwrap_or(u64::MAX),
        pending_by_kind: kind_counts(&view.pending_by_kind),
    }
}

// Entry ids are `mq1.<input>.<discriminator>.<parts...>.<generation>` with
// every component percent-encoded, so no component can contain a separator.
// A stream key carries a hex digest of scope and id only; the concrete
// stream key never leaves the server. A sampling row has no task key and
// decodes to nothing.

const ENTRY_ID_PREFIX: &str = "mq1";

/// Most ids one selector request may carry, in either list.
const MAX_SELECTOR_IDS: usize = 10_000;

fn percent_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' | b'~' => encoded.push(byte as char),
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                encoded.push('%');
                encoded.push(HEX[usize::from(byte >> 4)] as char);
                encoded.push(HEX[usize::from(byte & 0xF)] as char);
            }
        }
    }
    encoded
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = *bytes.get(index + 1)?;
            let low = *bytes.get(index + 2)?;
            let digit = |byte: u8| -> Option<u8> {
                match byte {
                    b'0'..=b'9' => Some(byte - b'0'),
                    b'A'..=b'F' => Some(byte - b'A' + 10),
                    b'a'..=b'f' => Some(byte - b'a' + 10),
                    _ => None,
                }
            };
            decoded.push(digit(high)? * 16 + digit(low)?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn encode_entry_id(input_name: &str, task_key: Option<&TaskKey>, generation: u64) -> String {
    let mut parts: Vec<String> = vec![ENTRY_ID_PREFIX.to_string(), percent_encode(input_name)];
    match task_key {
        Some(TaskKey::Vod(id)) => parts.push(format!("vod.{}", percent_encode(&id.to_string()))),
        Some(TaskKey::VodStr(id)) => parts.push(format!("vod_str.{}", percent_encode(id))),
        Some(TaskKey::Series(id)) => parts.push(format!("series.{}", percent_encode(&id.to_string()))),
        Some(TaskKey::SeriesStr(id)) => parts.push(format!("series_str.{}", percent_encode(id))),
        Some(TaskKey::Live(id)) => parts.push(format!("live.{}", percent_encode(&id.to_string()))),
        Some(TaskKey::LiveStr(id)) => parts.push(format!("live_str.{}", percent_encode(id))),
        Some(TaskKey::Stream { scope, id }) => {
            parts.push(format!("stream.{}", stream_key_digest(scope, id)));
        }
        None => parts.push("sampling".to_string()),
    }
    parts.push(generation.to_string());
    parts.join(".")
}

fn numeric_part(value: &str) -> Option<u32> { value.parse::<u32>().ok() }

fn is_stream_digest(value: &str) -> bool { value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) }

fn decode_entry_id(id: &str) -> Option<QueueEntryId> {
    let segments: Vec<&str> = id.split('.').collect();
    if segments.len() < 4 || segments.first() != Some(&ENTRY_ID_PREFIX) {
        return None;
    }
    let generation: u64 = segments.last()?.parse().ok()?;
    let body = &segments[1..segments.len() - 1];
    let (input_segment, key_segments) = body.split_first()?;
    let input_name: Arc<str> = Arc::from(percent_decode(input_segment)?.as_str());
    let decoded: Vec<String> = key_segments.iter().map(|segment| percent_decode(segment)).collect::<Option<_>>()?;
    let key = match decoded.as_slice() {
        [disc, value] if disc == "vod" => QueueEntryKey::Key(TaskKey::Vod(numeric_part(value)?)),
        [disc, value] if disc == "vod_str" => QueueEntryKey::Key(TaskKey::VodStr(Arc::from(value.as_str()))),
        [disc, value] if disc == "series" => QueueEntryKey::Key(TaskKey::Series(numeric_part(value)?)),
        [disc, value] if disc == "series_str" => QueueEntryKey::Key(TaskKey::SeriesStr(Arc::from(value.as_str()))),
        [disc, value] if disc == "live" => QueueEntryKey::Key(TaskKey::Live(numeric_part(value)?)),
        [disc, value] if disc == "live_str" => QueueEntryKey::Key(TaskKey::LiveStr(Arc::from(value.as_str()))),
        [disc, value] if disc == "stream" && is_stream_digest(value) => QueueEntryKey::StreamDigest(value.clone()),
        _ => return None,
    };
    Some(QueueEntryId { input_name, key, generation })
}

/// Reports whether an id has the minted sampling shape
/// `mq1.<input>.sampling.<generation>`. Sampling rows carry no task
/// key, so an exclude entry of this shape excludes nothing.
fn is_sampling_entry_id(id: &str) -> bool {
    let segments: Vec<&str> = id.split('.').collect();
    let [prefix, input, discriminator, generation] = segments.as_slice() else {
        return false;
    };
    *prefix == ENTRY_ID_PREFIX
        && *discriminator == "sampling"
        && percent_decode(input).is_some()
        && generation.parse::<u64>().is_ok()
}

fn entry_dto(view: &QueueEntryView) -> MetadataQueueEntryDto {
    // A stream row carries no title or group. The concrete stream key
    // holds a URL, so neither field may echo view text for such a row.
    let is_stream = matches!(view.task_key, Some(TaskKey::Stream { .. }));
    MetadataQueueEntryDto {
        id: encode_entry_id(view.input_name.as_ref(), view.task_key.as_ref(), view.generation),
        input: view.input_name.to_string(),
        entry_type: kind_dto(view.kind),
        tmdb: view.reason.has_tmdb_reason(),
        title: if is_stream { None } else { view.title.clone() },
        group: if is_stream { None } else { view.group.clone() },
        enqueued_at: view.enqueued_at,
    }
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(QUEUE_CACHE_CONTROL));
    response
}

fn json_response<T: Serialize>(status: StatusCode, value: &T) -> Response {
    no_store((status, Json(value)).into_response())
}

fn error_response(status: StatusCode, message: &str) -> Response {
    json_response(status, &serde_json::json!({ "error": message }))
}

fn queue_error_response(error: &QueueViewError) -> Response {
    error_response(StatusCode::BAD_REQUEST, &error.to_string())
}

fn action_result_dto(matched: usize, skipped: usize) -> MetadataQueueActionResultDto {
    MetadataQueueActionResultDto { matched, skipped }
}

async fn list_metadata_queue(
    State(app_state): State<Arc<AppState>>,
    Query(query): Query<MetadataQueueListQueryParamsDto>,
) -> Response {
    let manager = &app_state.metadata_manager;
    let filter = filter_from_dto(&MetadataQueueFilterDto::from(&query));
    let mut page_request = PageRequestDto { page: query.page, page_size: query.page_size };
    page_request.normalize_page();
    page_request.normalize_page_size();
    let page = QueuePageRequest { page: page_request.page, page_size: page_request.page_size };
    match manager.list_queue(&filter, &page).await {
        Ok(result) => {
            let entries: Vec<MetadataQueueEntryDto> = result.entries.iter().map(entry_dto).collect();
            let response = MetadataQueueListResponseDto {
                page: PagedResponseDto::new(entries, result.page, result.page_size, result.total),
                stats: stats_dto(&manager.queue_stats()),
            };
            json_response(StatusCode::OK, &response)
        }
        Err(error) => queue_error_response(&error),
    }
}

fn decode_selector_ids(ids: &[String]) -> (Vec<QueueEntryId>, usize) {
    let mut decoded = Vec::with_capacity(ids.len());
    let mut skipped = 0;
    for id in ids {
        match decode_entry_id(id) {
            Some(entry_id) => decoded.push(entry_id),
            None => skipped += 1,
        }
    }
    (decoded, skipped)
}

/// Decodes an exclude list. Unlike `ids`, a malformed exclude id rejects
/// the whole request: silently dropping it would act on rows the caller
/// meant to keep. Valid sampling ids carry no task key and exclude
/// nothing. Lists above the cap reject as well.
fn decode_exclude_ids(exclude: &[String]) -> Result<Vec<QueueEntryId>, &'static str> {
    if exclude.len() > MAX_SELECTOR_IDS {
        return Err("exclude list exceeds the maximum length");
    }
    let mut decoded = Vec::with_capacity(exclude.len());
    for id in exclude {
        if let Some(entry_id) = decode_entry_id(id) {
            decoded.push(entry_id);
        } else if !is_sampling_entry_id(id) {
            return Err("malformed exclude entry id");
        }
    }
    Ok(decoded)
}

fn count_response(matched: usize) -> MetadataQueueCountResponseDto {
    MetadataQueueCountResponseDto { matched: u64::try_from(matched).unwrap_or(u64::MAX) }
}

/// Counts what a delete or ignore with this selector would act on. The
/// selector, its caps and its validation match those actions; a
/// malformed exclude rejects the request instead of counting rows the
/// caller meant to keep.
async fn count_metadata_queue(
    State(app_state): State<Arc<AppState>>,
    Json(selector): Json<MetadataQueueSelectorDto>,
) -> Response {
    let manager = &app_state.metadata_manager;
    match &selector {
        MetadataQueueSelectorDto::Ids { ids } => {
            if ids.len() > MAX_SELECTOR_IDS {
                return error_response(StatusCode::BAD_REQUEST, "ids list exceeds the maximum length");
            }
            let (decoded, _) = decode_selector_ids(ids);
            json_response(StatusCode::OK, &count_response(manager.count_queue_entries(&decoded)))
        }
        MetadataQueueSelectorDto::Filter { filter, exclude } => {
            let excluded = match decode_exclude_ids(exclude) {
                Ok(excluded) => excluded,
                Err(message) => return error_response(StatusCode::BAD_REQUEST, message),
            };
            match manager.count_queue_by_filter(&filter_from_dto(filter), &excluded).await {
                Ok(matched) => json_response(StatusCode::OK, &count_response(matched)),
                Err(error) => queue_error_response(&error),
            }
        }
    }
}

async fn delete_metadata_queue(
    State(app_state): State<Arc<AppState>>,
    Json(selector): Json<MetadataQueueSelectorDto>,
) -> Response {
    let manager = &app_state.metadata_manager;
    match &selector {
        MetadataQueueSelectorDto::Ids { ids } => {
            if ids.len() > MAX_SELECTOR_IDS {
                return error_response(StatusCode::BAD_REQUEST, "ids list exceeds the maximum length");
            }
            let (decoded, skipped) = decode_selector_ids(ids);
            let result = manager.delete_queue_entries(&decoded);
            json_response(StatusCode::OK, &action_result_dto(result.matched, result.skipped + skipped))
        }
        MetadataQueueSelectorDto::Filter { filter, exclude } => {
            let excluded = match decode_exclude_ids(exclude) {
                Ok(excluded) => excluded,
                Err(message) => return error_response(StatusCode::BAD_REQUEST, message),
            };
            match manager.delete_queue_by_filter(&filter_from_dto(filter), &excluded).await {
                Ok(result) => json_response(StatusCode::OK, &action_result_dto(result.matched, result.skipped)),
                Err(error) => queue_error_response(&error),
            }
        }
    }
}

async fn ignore_metadata_queue(
    State(app_state): State<Arc<AppState>>,
    Json(selector): Json<MetadataQueueSelectorDto>,
) -> Response {
    let manager = &app_state.metadata_manager;
    match &selector {
        MetadataQueueSelectorDto::Ids { ids } => {
            if ids.len() > MAX_SELECTOR_IDS {
                return error_response(StatusCode::BAD_REQUEST, "ids list exceeds the maximum length");
            }
            let (decoded, skipped) = decode_selector_ids(ids);
            let result = manager.ignore_queue_entries(&decoded).await;
            json_response(StatusCode::OK, &action_result_dto(result.matched, result.skipped + skipped))
        }
        MetadataQueueSelectorDto::Filter { filter, exclude } => {
            let excluded = match decode_exclude_ids(exclude) {
                Ok(excluded) => excluded,
                Err(message) => return error_response(StatusCode::BAD_REQUEST, message),
            };
            match manager.ignore_queue_by_filter(&filter_from_dto(filter), &excluded).await {
                Ok(result) => json_response(StatusCode::OK, &action_result_dto(result.matched, result.skipped)),
                Err(error) => queue_error_response(&error),
            }
        }
    }
}

async fn pause_metadata_queue(
    State(app_state): State<Arc<AppState>>,
    Json(request): Json<MetadataQueuePauseRequestDto>,
) -> Response {
    let manager = &app_state.metadata_manager;
    match request.scope {
        MetadataQueuePauseScopeDto::Global => {
            if request.paused {
                manager.pause_queue_global();
            } else {
                manager.resume_queue_global();
            }
        }
        MetadataQueuePauseScopeDto::Type => {
            let Some(entry_type) = request.entry_type else {
                return error_response(StatusCode::BAD_REQUEST, "pause scope `type` requires `type`");
            };
            let kind = kind_from_dto(entry_type);
            if request.paused {
                manager.pause_queue_type(kind);
            } else {
                manager.resume_queue_type(kind);
            }
        }
        MetadataQueuePauseScopeDto::Input => {
            let Some(input) = request.input.as_deref().filter(|input| !input.is_empty()) else {
                return error_response(StatusCode::BAD_REQUEST, "pause scope `input` requires `input`");
            };
            if request.paused {
                manager.pause_queue_input(input);
            } else {
                manager.resume_queue_input(input);
            }
        }
    }
    json_response(StatusCode::OK, &pause_dto(&manager.queue_pause_state()))
}

fn read_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/metadata-queue", get(list_metadata_queue))
        .route("/metadata-queue/count", post(count_metadata_queue))
}

fn write_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/metadata-queue/delete", post(delete_metadata_queue))
        .route("/metadata-queue/ignore", post(ignore_metadata_queue))
        .route("/metadata-queue/pause", post(pause_metadata_queue))
}

pub(in crate::api::endpoints) fn metadata_queue_api_register_with_permissions(
    app_state: &Arc<AppState>,
) -> Router<Arc<AppState>> {
    let read_routes = read_routes().layer(permission_layer!(app_state, Permission::PlaylistRead));
    let write_routes = write_routes().layer(permission_layer!(app_state, Permission::PlaylistWrite));
    Router::new().merge(read_routes).merge(write_routes)
}

pub(in crate::api::endpoints) fn metadata_queue_api_register_unprotected() -> Router<Arc<AppState>> {
    read_routes().merge(write_routes())
}

/// Coalesces manager queue changes into at most one bus event per interval.
/// The event carries counts only; clients re-read list and statistics.
async fn run_metadata_queue_producer(
    manager: Arc<MetadataUpdateManager>,
    events: Arc<crate::api::model::EventManager>,
    shutdown: CancellationToken,
) {
    let mut seen = manager.queue_change_version();
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            () = manager.wait_queue_changed_since(seen) => {}
        }
        // Changes landing inside the window are superseded by the snapshot
        // taken after the window, so a burst becomes one event.
        tokio::select! {
            () = shutdown.cancelled() => return,
            () = tokio::time::sleep(METADATA_QUEUE_EVENT_INTERVAL) => {}
        }
        seen = manager.queue_change_version();
        if events.has_event_receivers() {
            events.send_event(EventMessage::MetadataQueueChanged(counts_dto(&manager)));
        }
    }
}

/// Starts the queue change producer. It ends with the shutdown token.
pub(in crate::api) fn spawn_metadata_queue_producer(
    app_state: &Arc<AppState>,
    shutdown: &CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(run_metadata_queue_producer(
        Arc::clone(&app_state.metadata_manager),
        Arc::clone(&app_state.event_manager),
        shutdown.clone(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{api::model::create_test_app_state, auth::create_jwt_web_user, model::Config};
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt;
    use shared::model::{PlaylistItemType, UserId, WebAuthConfigDto, WebUiConfigDto};
    use tower::ServiceExt;
    use tuliprox_core::model::{ProviderIdType, ResolveReason, UpdateTask};

    type TestRouter = Router;

    async fn call(
        router: &TestRouter,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<&str>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header("Authorization", format!("Bearer {token}"));
        }
        if body.is_some() {
            builder = builder.header(axum::http::header::CONTENT_TYPE, "application/json");
        }
        let request = builder.body(body.map_or_else(Body::empty, |text| Body::from(text.to_string()))).unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes().to_vec();
        (status, headers, bytes)
    }

    fn config_with_web_auth() -> Config {
        let web_ui = WebUiConfigDto {
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "metadata-queue-test".to_string(),
                secret: "metadata-queue-test-secret".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        Config { web_ui: Some((&web_ui).into()), ..Default::default() }
    }

    async fn queue_vod(state: &Arc<AppState>, id: u32, tmdb: bool) {
        let reason = if tmdb { ResolveReason::Tmdb.into() } else { ResolveReason::Info.into() };
        state
            .metadata_manager
            .queue_task(
                Arc::from("input_a"),
                UpdateTask::ResolveVod { id: ProviderIdType::Id(id), reason, delay: 0, source_last_modified: None },
            )
            .await;
        tokio::task::yield_now().await;
    }

    const STREAM_URL: &str =
        "http://streamuser9:streampass9@provider9.example:8080/path/secret9.m3u8?token=querysecret9&x=1";

    async fn queue_probe_stream_without_unique_id(state: &Arc<AppState>) {
        state
            .metadata_manager
            .queue_task(
                Arc::from("input_a"),
                UpdateTask::ProbeStream {
                    probe_scope: Arc::from("portal"),
                    unique_id: String::new(),
                    url: STREAM_URL.to_string(),
                    item_type: PlaylistItemType::Video,
                    reason: ResolveReason::MissingDetails.into(),
                    delay: 0,
                },
            )
            .await;
        tokio::task::yield_now().await;
    }

    fn wrong_digest_id(id: &str) -> String {
        let mut segments: Vec<&str> = id.split('.').collect();
        assert_eq!(segments.len(), 5, "stream entry id shape: {id}");
        assert_eq!(segments[2], "stream", "stream entry id shape: {id}");
        segments[3] = "0000000000000000000000000000000000000000000000000000000000000000";
        segments.join(".")
    }

    fn list_of(body: &[u8]) -> MetadataQueueListResponseDto { serde_json::from_slice(body).unwrap() }

    #[test]
    fn metadata_queue_entry_id_round_trip_covers_every_key_variant() {
        let keys = [
            TaskKey::Vod(42),
            TaskKey::VodStr(Arc::from("vod-1")),
            TaskKey::Series(7),
            TaskKey::SeriesStr(Arc::from("series.2")),
            TaskKey::Live(3),
            TaskKey::LiveStr(Arc::from("live x")),
        ];
        for key in keys {
            let encoded = encode_entry_id("my input.v2", Some(&key), 9);
            assert!(!encoded.contains("://"), "id must not carry a raw URL: {encoded}");
            assert!(!encoded.contains(' '), "id is a single token: {encoded}");
            let decoded = decode_entry_id(&encoded).expect("id decodes");
            assert_eq!(
                decoded,
                QueueEntryId { input_name: Arc::from("my input.v2"), key: QueueEntryKey::Key(key), generation: 9 }
            );
        }

        let stream_key = TaskKey::Stream { scope: Arc::from("portal/a"), id: Arc::from("http://example.test/x y.ts") };
        let digest = stream_key_digest("portal/a", "http://example.test/x y.ts");
        assert_eq!(digest.len(), 64);
        let encoded = encode_entry_id("my input.v2", Some(&stream_key), 9);
        assert_eq!(encoded, format!("mq1.my%20input%2Ev2.stream.{digest}.9"));
        assert!(!encoded.contains("example.test"), "id must not carry the stream id: {encoded}");
        assert!(!encoded.contains("portal"), "id must not carry the stream scope: {encoded}");
        assert_eq!(
            decode_entry_id(&encoded),
            Some(QueueEntryId {
                input_name: Arc::from("my input.v2"),
                key: QueueEntryKey::StreamDigest(digest),
                generation: 9,
            })
        );
    }

    #[test]
    fn metadata_queue_entry_id_rejects_malformed_and_sampling_ids() {
        for malformed in [
            "",
            "mq1",
            "mq1.a.vod",
            "xx.a.vod.1.2",
            "mq1.a.vod.x.2",
            "mq1.a.vod.%zz.2",
            "mq1.a.stream.zzz.2",
            "mq1.a.stream.000000000000000000000000000000000000000000000000000000000000000.2",
            "mq1.a.stream.00000000000000000000000000000000000000000000000000000000000000000.2",
            "mq1.a.stream.portal.http%3A%2F%2Fexample.test.2",
        ] {
            assert_eq!(decode_entry_id(malformed), None, "malformed id decodes to nothing: {malformed}");
        }
        let sampling_id = encode_entry_id("input_a", None, 0);
        assert_eq!(decode_entry_id(&sampling_id), None, "sampling rows have no deletable id");
    }

    #[test]
    fn metadata_queue_entry_dto_maps_tmdb_flag_and_sampling_row() {
        use tuliprox_core::model::ResolveReasonSet;
        let view = QueueEntryView {
            input_name: Arc::from("input_a"),
            task_key: Some(TaskKey::Vod(5)),
            generation: 2,
            kind: QueueTaskKind::ResolveVod,
            enqueued_at: 123,
            reason: ResolveReason::Tmdb.into(),
            item_type: None,
            title: Some("Title".to_string()),
            group: Some("Group".to_string()),
        };
        let dto = entry_dto(&view);
        assert!(dto.tmdb);
        assert_eq!(dto.entry_type, MetadataQueueKindDto::ResolveVod);
        assert_eq!(dto.title.as_deref(), Some("Title"));
        assert_eq!(dto.group.as_deref(), Some("Group"));
        assert_eq!(dto.enqueued_at, 123);
        assert_eq!(
            decode_entry_id(&dto.id),
            Some(QueueEntryId {
                input_name: Arc::from("input_a"),
                key: QueueEntryKey::Key(TaskKey::Vod(5)),
                generation: 2,
            })
        );

        let stream_view = QueueEntryView {
            task_key: Some(TaskKey::Stream { scope: Arc::from("portal"), id: Arc::from(STREAM_URL) }),
            kind: QueueTaskKind::ProbeVod,
            generation: 6,
            title: Some(STREAM_URL.to_string()),
            group: Some(STREAM_URL.to_string()),
            ..view.clone()
        };
        let stream_dto = entry_dto(&stream_view);
        assert_eq!(stream_dto.title, None);
        assert_eq!(stream_dto.group, None);
        assert!(!stream_dto.id.contains("streamuser9"), "stream id carries no URL part: {}", stream_dto.id);
        assert_eq!(
            decode_entry_id(&stream_dto.id),
            Some(QueueEntryId {
                input_name: Arc::from("input_a"),
                key: QueueEntryKey::StreamDigest(stream_key_digest("portal", STREAM_URL)),
                generation: 6,
            })
        );

        let sampling_view = QueueEntryView {
            task_key: None,
            kind: QueueTaskKind::Sampling,
            reason: ResolveReasonSet::default(),
            generation: 0,
            ..view
        };
        let sampling_dto = entry_dto(&sampling_view);
        assert_eq!(sampling_dto.entry_type, MetadataQueueKindDto::Sampling);
        assert!(!sampling_dto.tmdb);
        assert_eq!(decode_entry_id(&sampling_dto.id), None);
    }

    #[tokio::test]
    async fn metadata_queue_read_user_lists_but_write_actions_are_forbidden() -> Result<(), Box<dyn std::error::Error>>
    {
        let config = config_with_web_auth();
        let Some(web_auth) = config.web_ui.as_ref().and_then(|web_ui| web_ui.auth.as_ref()) else {
            return Err("missing web auth".into());
        };
        let reader =
            create_jwt_web_user(web_auth, "reader", Permission::PlaylistRead.into(), 0, UserId::from("web:reader"))?;
        let writer = create_jwt_web_user(
            web_auth,
            "writer",
            Permission::PlaylistRead | Permission::PlaylistWrite,
            0,
            UserId::from("web:writer"),
        )?;
        let state = create_test_app_state(config);
        let router = metadata_queue_api_register_with_permissions(&state).with_state(Arc::clone(&state));

        let (status, headers, body) = call(&router, "GET", "/metadata-queue", Some(&reader), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "private, no-store");
        let listed = list_of(&body);
        assert_eq!(listed.page.items.len(), 0);
        assert_eq!(listed.page.total_items, 0);
        assert_eq!(listed.stats.pending_total, 0);
        assert_eq!(listed.stats.pause, MetadataQueuePauseDto::default());

        let (status, _, _) =
            call(&router, "POST", "/metadata-queue/delete", Some(&reader), Some(r#"{"ids":[]}"#)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _, _) =
            call(&router, "POST", "/metadata-queue/pause", Some(&reader), Some(r#"{"scope":"global","paused":true}"#))
                .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(!state.metadata_manager.queue_pause_state().global_paused);

        let (status, _, body) =
            call(&router, "POST", "/metadata-queue/pause", Some(&writer), Some(r#"{"scope":"global","paused":true}"#))
                .await;
        assert_eq!(status, StatusCode::OK);
        let pause: MetadataQueuePauseDto = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            pause,
            MetadataQueuePauseDto { global_paused: true, paused_types: Vec::new(), paused_inputs: Vec::new() }
        );

        let (status, _, body) = call(&router, "GET", "/metadata-queue", Some(&writer), None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(list_of(&body).stats.pause.global_paused);
        Ok(())
    }

    #[tokio::test]
    async fn metadata_queue_unknown_ids_are_skipped_and_pause_scopes_validate() {
        let state = create_test_app_state(Config::default());
        let router = metadata_queue_api_register_unprotected().with_state(Arc::clone(&state));
        let unknown_id = encode_entry_id("nope", Some(&TaskKey::Vod(999)), 3);

        let body = format!(r#"{{"ids":["{unknown_id}","not-an-id"]}}"#);
        let (status, headers, bytes) = call(&router, "POST", "/metadata-queue/delete", None, Some(&body)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "private, no-store");
        let result: MetadataQueueActionResultDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result, MetadataQueueActionResultDto { matched: 0, skipped: 2 });

        let body = format!(r#"{{"ids":["{unknown_id}"]}}"#);
        let (status, _, bytes) = call(&router, "POST", "/metadata-queue/ignore", None, Some(&body)).await;
        assert_eq!(status, StatusCode::OK);
        let result: MetadataQueueActionResultDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result, MetadataQueueActionResultDto { matched: 0, skipped: 1 });

        let (status, _, bytes) =
            call(&router, "POST", "/metadata-queue/pause", None, Some(r#"{"scope":"type","paused":true}"#)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["error"],
            "pause scope `type` requires `type`"
        );

        let (status, _, _) =
            call(&router, "POST", "/metadata-queue/pause", None, Some(r#"{"scope":"input","paused":true}"#)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, _) =
            call(&router, "POST", "/metadata-queue/pause", None, Some(r#"{"scope":"input","input":"","paused":true}"#))
                .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _, bytes) = call(
            &router,
            "POST",
            "/metadata-queue/pause",
            None,
            Some(r#"{"scope":"type","type":"resolve_vod","paused":true}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let pause: MetadataQueuePauseDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(pause.paused_types, vec![MetadataQueueKindDto::ResolveVod]);

        let (status, _, bytes) = call(
            &router,
            "POST",
            "/metadata-queue/pause",
            None,
            Some(r#"{"scope":"input","input":"input_a","paused":true}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let pause: MetadataQueuePauseDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(pause.paused_inputs, vec!["input_a".to_string()]);

        let (status, _, _) = call(
            &router,
            "POST",
            "/metadata-queue/pause",
            None,
            Some(r#"{"scope":"input","input":"input_a","paused":false}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(state.metadata_manager.queue_pause_state().paused_inputs, Vec::<String>::new());
    }

    #[tokio::test]
    async fn metadata_queue_bad_regex_is_a_bad_request() {
        let state = create_test_app_state(Config::default());
        let router = metadata_queue_api_register_unprotected().with_state(Arc::clone(&state));

        let (status, _, bytes) = call(&router, "GET", "/metadata-queue?regex=%28", None, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let error_value = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap();
        let error = error_value["error"].as_str().unwrap();
        assert_eq!(error, "invalid queue regex: pattern does not compile");

        let (status, _, _) =
            call(&router, "POST", "/metadata-queue/delete", None, Some(r#"{"filter":{"regex":"("}}"#)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, _) = call(
            &router,
            "POST",
            "/metadata-queue/ignore",
            None,
            Some(r#"{"filter":{"regex":"(","regexTarget":"group"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn metadata_queue_count_subtracts_exclusions_still_in_the_queue() -> Result<(), Box<dyn std::error::Error>> {
        let config = config_with_web_auth();
        let Some(web_auth) = config.web_ui.as_ref().and_then(|web_ui| web_ui.auth.as_ref()) else {
            return Err("missing web auth".into());
        };
        let reader =
            create_jwt_web_user(web_auth, "reader", Permission::PlaylistRead.into(), 0, UserId::from("web:reader"))?;
        let state = create_test_app_state(config);
        queue_vod(&state, 1, false).await;
        queue_vod(&state, 2, false).await;
        queue_vod(&state, 3, false).await;
        let router = metadata_queue_api_register_with_permissions(&state).with_state(Arc::clone(&state));

        let (status, _, body) = call(&router, "GET", "/metadata-queue?input=input_a", Some(&reader), None).await;
        assert_eq!(status, StatusCode::OK);
        let listed = list_of(&body);
        assert_eq!(listed.page.total_items, 3);
        let first_id = listed.page.items.first().map_or_else(|| "missing".to_string(), |entry| entry.id.clone());
        let departed_id = encode_entry_id("input_a", Some(&TaskKey::Vod(999)), 1);

        // A read user may count; the excluded entry still in the queue
        // leaves the count, the departed exclusion does not.
        let body = format!(r#"{{"filter":{{"input":"input_a"}},"exclude":["{first_id}","{departed_id}"]}}"#);
        let (status, headers, bytes) = call(&router, "POST", "/metadata-queue/count", Some(&reader), Some(&body)).await;
        assert_eq!(status, StatusCode::OK, "count body: {}", String::from_utf8_lossy(&bytes));
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "private, no-store");
        let count: MetadataQueueCountResponseDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(count, MetadataQueueCountResponseDto { matched: 2 });

        let body = format!(r#"{{"filter":{{"input":"input_a"}},"exclude":["{first_id}"]}}"#);
        let (status, _, _) = call(&router, "POST", "/metadata-queue/delete", Some(&reader), Some(&body)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "count is a read, delete stays a write");

        let (status, _, _) =
            call(&router, "POST", "/metadata-queue/count", Some(&reader), Some(r#"{"filter":{},"exclude":["bad"]}"#))
                .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "a malformed exclude rejects the count");

        let (status, _, _) =
            call(&router, "POST", "/metadata-queue/count", Some(&reader), Some(r#"{"filter":{"regex":"("}}"#)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "a bad regex rejects the count");

        let body = format!(r#"{{"filter":{{"input":"input_a"}},"exclude":["{first_id}","{first_id}"]}}"#);
        let (status, _, bytes) = call(&router, "POST", "/metadata-queue/count", Some(&reader), Some(&body)).await;
        assert_eq!(status, StatusCode::OK);
        let count: MetadataQueueCountResponseDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(count.matched, 2, "a repeated exclusion leaves the count once");
        Ok(())
    }

    #[tokio::test]
    async fn metadata_queue_head_and_get_never_act() {
        let state = create_test_app_state(Config::default());
        let router = metadata_queue_api_register_unprotected().with_state(Arc::clone(&state));

        let (status, _, bytes) = call(&router, "HEAD", "/metadata-queue/delete", None, None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(bytes, Vec::<u8>::new());
        let (status, _, _) = call(&router, "GET", "/metadata-queue/pause", None, None).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        let (status, _, bytes) = call(&router, "HEAD", "/metadata-queue", None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, Vec::<u8>::new());
        assert!(!state.metadata_manager.queue_pause_state().global_paused);
    }

    #[tokio::test]
    async fn metadata_queue_lists_entries_and_deletes_by_id_and_filter() {
        let state = create_test_app_state(Config::default());
        let router = metadata_queue_api_register_unprotected().with_state(Arc::clone(&state));
        state.metadata_manager.pause_queue_global();
        queue_vod(&state, 42, true).await;
        queue_vod(&state, 43, false).await;

        let (status, _, bytes) = call(&router, "GET", "/metadata-queue?input=input_a", None, None).await;
        assert_eq!(status, StatusCode::OK);
        let listed = list_of(&bytes);
        assert_eq!(listed.page.total_items, 2);
        assert_eq!(listed.page.items.len(), 2);
        assert_eq!(listed.stats.pending_total, 2);
        assert_eq!(
            listed.stats.pending_by_kind,
            vec![MetadataQueueKindCountDto { entry_type: MetadataQueueKindDto::ResolveVod, count: 2 }]
        );
        assert!(listed.stats.pause.global_paused);
        assert!(listed.stats.oldest_pending_age_secs.is_some_and(|age| age >= 0));
        let wire = String::from_utf8(bytes).unwrap();
        assert!(!wire.contains("\"url\""), "no stream URL on the wire: {wire}");
        let tmdb_entry = listed.page.items.iter().find(|entry| entry.tmdb).expect("tmdb entry listed");
        assert_eq!(tmdb_entry.input, "input_a");
        assert_eq!(tmdb_entry.entry_type, MetadataQueueKindDto::ResolveVod);
        assert!(tmdb_entry.enqueued_at > 0);
        assert_eq!(tmdb_entry.title, None);
        let tmdb_id = tmdb_entry.id.clone();

        let body = format!(r#"{{"ids":["{tmdb_id}"]}}"#);
        let (status, _, bytes) = call(&router, "POST", "/metadata-queue/delete", None, Some(&body)).await;
        assert_eq!(status, StatusCode::OK);
        let result: MetadataQueueActionResultDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result, MetadataQueueActionResultDto { matched: 1, skipped: 0 });

        let (status, _, bytes) = call(
            &router,
            "POST",
            "/metadata-queue/delete",
            None,
            Some(r#"{"filter":{"input":"input_a","type":"resolve_vod"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let result: MetadataQueueActionResultDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result, MetadataQueueActionResultDto { matched: 1, skipped: 0 });

        let (status, _, bytes) = call(&router, "GET", "/metadata-queue", None, None).await;
        assert_eq!(status, StatusCode::OK);
        let listed = list_of(&bytes);
        assert_eq!(listed.page.total_items, 0);
        assert_eq!(listed.stats.pending_total, 0);
    }

    #[tokio::test]
    async fn metadata_queue_stream_listing_hides_url_and_delete_by_id_works() {
        let state = create_test_app_state(Config::default());
        let router = metadata_queue_api_register_unprotected().with_state(Arc::clone(&state));
        state.metadata_manager.pause_queue_global();
        queue_probe_stream_without_unique_id(&state).await;

        let (status, _, bytes) = call(&router, "GET", "/metadata-queue?input=input_a", None, None).await;
        assert_eq!(status, StatusCode::OK);
        let wire = String::from_utf8(bytes.clone()).unwrap();
        for secret in [STREAM_URL, "streamuser9", "streampass9", "querysecret9", "provider9.example", "secret9"] {
            assert!(!wire.contains(secret), "wire must not contain {secret:?}: {wire}");
        }
        let listed = list_of(&bytes);
        assert_eq!(listed.page.total_items, 1);
        assert_eq!(listed.page.items.len(), 1);
        assert_eq!(listed.page.items[0].entry_type, MetadataQueueKindDto::ProbeVod);
        assert_eq!(listed.page.items[0].title, None);
        assert_eq!(listed.page.items[0].group, None);
        let entry_id = listed.page.items[0].id.clone();
        let segments: Vec<&str> = entry_id.split('.').collect();
        assert_eq!(segments.len(), 5, "stream entry id shape: {entry_id}");
        assert_eq!(segments[0], "mq1");
        assert_eq!(segments[1], "input_a");
        assert_eq!(segments[2], "stream");
        assert_eq!(segments[3].len(), 64);
        assert!(segments[3].bytes().all(|byte| byte.is_ascii_hexdigit()), "digest is hex: {entry_id}");

        let body = format!(r#"{{"ids":["{entry_id}"]}}"#);
        let (status, _, bytes) = call(&router, "POST", "/metadata-queue/delete", None, Some(&body)).await;
        assert_eq!(status, StatusCode::OK);
        let result: MetadataQueueActionResultDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result, MetadataQueueActionResultDto { matched: 1, skipped: 0 });

        let (status, _, bytes) = call(&router, "GET", "/metadata-queue", None, None).await;
        assert_eq!(status, StatusCode::OK);
        let listed = list_of(&bytes);
        assert_eq!(listed.page.total_items, 0);
        assert_eq!(listed.stats.pending_total, 0);
    }

    #[tokio::test]
    async fn metadata_queue_stream_ignore_by_id_works_and_wrong_digest_skips() {
        let state = create_test_app_state(Config::default());
        let router = metadata_queue_api_register_unprotected().with_state(Arc::clone(&state));
        state.metadata_manager.pause_queue_global();
        queue_probe_stream_without_unique_id(&state).await;

        let (status, _, bytes) = call(&router, "GET", "/metadata-queue?input=input_a", None, None).await;
        assert_eq!(status, StatusCode::OK);
        let listed = list_of(&bytes);
        assert_eq!(listed.page.total_items, 1);
        let entry_id = listed.page.items[0].id.clone();
        let wrong_id = wrong_digest_id(&entry_id);
        assert_ne!(wrong_id, entry_id);

        let body = format!(r#"{{"ids":["{wrong_id}"]}}"#);
        let (status, _, bytes) = call(&router, "POST", "/metadata-queue/delete", None, Some(&body)).await;
        assert_eq!(status, StatusCode::OK);
        let result: MetadataQueueActionResultDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result, MetadataQueueActionResultDto { matched: 0, skipped: 1 });

        let (status, _, bytes) = call(&router, "POST", "/metadata-queue/ignore", None, Some(&body)).await;
        assert_eq!(status, StatusCode::OK);
        let result: MetadataQueueActionResultDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result, MetadataQueueActionResultDto { matched: 0, skipped: 1 });

        let (status, _, bytes) = call(&router, "GET", "/metadata-queue", None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list_of(&bytes).page.total_items, 1);

        let body = format!(r#"{{"ids":["{entry_id}"]}}"#);
        let (status, _, bytes) = call(&router, "POST", "/metadata-queue/ignore", None, Some(&body)).await;
        assert_eq!(status, StatusCode::OK);
        let result: MetadataQueueActionResultDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result, MetadataQueueActionResultDto { matched: 1, skipped: 0 });

        let (status, _, bytes) = call(&router, "GET", "/metadata-queue", None, None).await;
        assert_eq!(status, StatusCode::OK);
        let listed = list_of(&bytes);
        assert_eq!(listed.page.total_items, 0);
        assert_eq!(listed.stats.pending_total, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn metadata_queue_producer_coalesces_bursts_to_one_event_per_second() {
        let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
        let events = Arc::new(crate::api::model::EventManager::new());
        let mut receiver = events.get_event_channel();
        let shutdown = CancellationToken::new();
        let handle =
            tokio::spawn(run_metadata_queue_producer(Arc::clone(&manager), Arc::clone(&events), shutdown.clone()));
        tokio::task::yield_now().await;

        manager.pause_queue_global();
        manager.resume_queue_global();
        manager.pause_queue_type(QueueTaskKind::ResolveVod);
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_millis(999)).await;
        tokio::task::yield_now().await;
        assert!(receiver.try_recv().is_err(), "no event before the coalescing window ends");

        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        let first = receiver.try_recv().expect("one coalesced event after one second");
        assert_eq!(
            first,
            EventMessage::MetadataQueueChanged(MetadataQueueCountsDto {
                pending_total: 0,
                pending_by_kind: Vec::new()
            })
        );
        assert!(receiver.try_recv().is_err(), "the burst produced exactly one event");

        manager.resume_queue_type(QueueTaskKind::ResolveVod);
        manager.pause_queue_global();
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        let second = receiver.try_recv().expect("second window emits one event");
        assert!(matches!(second, EventMessage::MetadataQueueChanged(_)));
        assert!(receiver.try_recv().is_err(), "exactly one event per window");

        shutdown.cancel();
        tokio::task::yield_now().await;
        assert!(handle.await.is_ok(), "producer stops on shutdown");
        manager.resume_queue_global();
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        assert!(receiver.try_recv().is_err(), "no events after shutdown");
    }

    #[tokio::test]
    async fn metadata_queue_flat_query_with_tmdb_bool_lists() {
        let state = create_test_app_state(Config::default());
        let router = metadata_queue_api_register_unprotected().with_state(Arc::clone(&state));
        state.metadata_manager.pause_queue_global();
        queue_vod(&state, 42, true).await;
        queue_vod(&state, 43, false).await;

        let (status, _, bytes) = call(
            &router,
            "GET",
            "/metadata-queue?page=1&pageSize=25&tmdb=true&type=resolve_vod&regexTarget=group",
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let listed = list_of(&bytes);
        assert_eq!(listed.page.total_items, 1);
        assert_eq!(listed.page.items.len(), 1);
        assert!(listed.page.items[0].tmdb);
    }

    #[tokio::test]
    async fn metadata_queue_empty_filter_strings_are_ignored() {
        let state = create_test_app_state(Config::default());
        let router = metadata_queue_api_register_unprotected().with_state(Arc::clone(&state));
        state.metadata_manager.pause_queue_global();
        queue_vod(&state, 42, true).await;
        queue_vod(&state, 43, false).await;

        let (status, _, bytes) = call(&router, "GET", "/metadata-queue?input=&regex=", None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list_of(&bytes).page.total_items, 2);
    }

    #[tokio::test]
    async fn metadata_queue_filter_selector_skips_excluded_ids() {
        let state = create_test_app_state(Config::default());
        let router = metadata_queue_api_register_unprotected().with_state(Arc::clone(&state));
        state.metadata_manager.pause_queue_global();
        queue_vod(&state, 42, true).await;
        queue_vod(&state, 43, false).await;

        let (status, _, bytes) = call(&router, "GET", "/metadata-queue?input=input_a", None, None).await;
        assert_eq!(status, StatusCode::OK);
        let listed = list_of(&bytes);
        assert_eq!(listed.page.total_items, 2);
        let excluded_id = listed.page.items[0].id.clone();

        let body = format!(r#"{{"filter":{{"input":"input_a"}},"exclude":["{excluded_id}"]}}"#);
        let (status, _, bytes) = call(&router, "POST", "/metadata-queue/delete", None, Some(&body)).await;
        assert_eq!(status, StatusCode::OK);
        let result: MetadataQueueActionResultDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result.matched, 1);

        let (status, _, bytes) = call(&router, "GET", "/metadata-queue?input=input_a", None, None).await;
        assert_eq!(status, StatusCode::OK);
        let remaining = list_of(&bytes);
        assert_eq!(remaining.page.total_items, 1);
        assert_eq!(remaining.page.items[0].id, excluded_id, "the excluded row stays queued");
    }

    #[tokio::test]
    async fn metadata_queue_malformed_exclude_id_is_a_bad_request() {
        let state = create_test_app_state(Config::default());
        let router = metadata_queue_api_register_unprotected().with_state(Arc::clone(&state));
        state.metadata_manager.pause_queue_global();
        queue_vod(&state, 42, true).await;

        let body = r#"{"filter":{"input":"input_a"},"exclude":["not-an-id"]}"#;
        let (status, _, _) = call(&router, "POST", "/metadata-queue/delete", None, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, _) = call(&router, "POST", "/metadata-queue/ignore", None, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _, bytes) = call(&router, "GET", "/metadata-queue?input=input_a", None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list_of(&bytes).page.total_items, 1, "a rejected exclude deletes nothing");
    }

    #[tokio::test]
    async fn metadata_queue_sampling_id_in_exclude_is_a_noop_not_a_bad_request() {
        let state = create_test_app_state(Config::default());
        let router = metadata_queue_api_register_unprotected().with_state(Arc::clone(&state));
        state.metadata_manager.pause_queue_global();
        queue_vod(&state, 42, true).await;
        queue_vod(&state, 43, false).await;

        let sampling_id = encode_entry_id("input_a", None, 0);
        assert_eq!(sampling_id, "mq1.input_a.sampling.0");

        for malformed in
            ["mq1.input_a.sampling", "mq1.input_a.sampling.x", "mq1.%zz.sampling.0", "mq1.input_a.sampling.0.extra"]
        {
            let body = format!(r#"{{"filter":{{"input":"input_a"}},"exclude":["{malformed}"]}}"#);
            let (status, _, _) = call(&router, "POST", "/metadata-queue/delete", None, Some(&body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "malformed sampling exclude rejects: {malformed}");
        }
        let (status, _, bytes) = call(&router, "GET", "/metadata-queue?input=input_a", None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list_of(&bytes).page.total_items, 2, "rejected excludes delete nothing");

        let body = format!(r#"{{"filter":{{"input":"input_a"}},"exclude":["{sampling_id}"]}}"#);
        let (status, _, bytes) = call(&router, "POST", "/metadata-queue/delete", None, Some(&body)).await;
        assert_eq!(status, StatusCode::OK, "valid sampling exclude is a no-op: {}", String::from_utf8_lossy(&bytes));
        let result: MetadataQueueActionResultDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result, MetadataQueueActionResultDto { matched: 2, skipped: 0 });

        queue_vod(&state, 44, false).await;
        let body = format!(r#"{{"filter":{{"input":"input_a"}},"exclude":["{sampling_id}"]}}"#);
        let (status, _, bytes) = call(&router, "POST", "/metadata-queue/ignore", None, Some(&body)).await;
        assert_eq!(status, StatusCode::OK, "sampling exclude is a no-op for ignore too");
        let result: MetadataQueueActionResultDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result, MetadataQueueActionResultDto { matched: 1, skipped: 0 });
    }

    #[tokio::test]
    async fn metadata_queue_selector_caps_ids_and_exclude_at_10000() {
        let state = create_test_app_state(Config::default());
        let router = metadata_queue_api_register_unprotected().with_state(Arc::clone(&state));
        let many_ids: Vec<String> = (0..10_001).map(|index| format!("x{index}")).collect();

        let body = serde_json::json!({ "ids": many_ids }).to_string();
        let (status, _, _) = call(&router, "POST", "/metadata-queue/delete", None, Some(&body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "ids above the cap are rejected");

        let body = serde_json::json!({ "filter": { "input": "input_a" }, "exclude": many_ids }).to_string();
        let (status, _, _) = call(&router, "POST", "/metadata-queue/ignore", None, Some(&body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "exclude above the cap is rejected");

        let body = serde_json::json!({ "ids": ["not-an-id"] }).to_string();
        let (status, _, bytes) = call(&router, "POST", "/metadata-queue/delete", None, Some(&body)).await;
        assert_eq!(status, StatusCode::OK, "malformed ids still count as skipped under the cap");
        let result: MetadataQueueActionResultDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result, MetadataQueueActionResultDto { matched: 0, skipped: 1 });
    }
}
