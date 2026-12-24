use crate::api::{
    api_utils::stream_json_or_bin_response_stream, auth_middleware::permission_layer,
    endpoints::extract_accept_header::ExtractAcceptHeader, model::AppState,
};
use axum::{
    extract::{Query, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Json, Router,
};
use shared::{
    error::TuliproxError,
    model::{
        permission::Permission, ChangeBouquetChannelsDto, ChosenChannelDto, ChosenChannelsDto, OverrideEntryState,
        OverrideItemKind, SaveTargetBouquetDto, TargetBouquetDto, TargetBouquetMode, TargetBouquetStatusDto,
        TargetBouquetStreamEventDto, XtreamCluster,
    },
};
use std::{collections::BTreeMap, sync::Arc};
use tuliprox_core::model::{ConfigInput, ConfigInputFlags, ConfigTarget, InputAliasMap, SourcesConfig};

const MAX_CHANNEL_NAME_CHARS: usize = 200;

pub fn target_bouquet_api_register_with_permissions(app_state: &Arc<AppState>) -> Router<Arc<AppState>> {
    let read_routes = Router::new()
        .route("/target-bouquets/status", get(get_target_bouquet_status))
        .route("/target-bouquets/groups", get(get_target_bouquet_groups))
        .route("/target-bouquets/channels", get(get_target_bouquet_channels))
        .layer(permission_layer!(app_state, Permission::PlaylistRead));

    let write_routes = Router::new()
        .route("/target-bouquets/selection", put(save_target_bouquet_handler))
        .route("/target-bouquets/selection", delete(delete_target_bouquet_handler))
        .route("/target-bouquets/channels", post(change_target_bouquet_channels))
        .layer(permission_layer!(app_state, Permission::PlaylistWrite));

    Router::new().merge(read_routes).merge(write_routes)
}

pub fn target_bouquet_api_register_unprotected() -> Router<Arc<AppState>> {
    Router::new()
        .route("/target-bouquets/status", get(get_target_bouquet_status))
        .route("/target-bouquets/groups", get(get_target_bouquet_groups))
        .route("/target-bouquets/channels", get(get_target_bouquet_channels))
        .route("/target-bouquets/selection", put(save_target_bouquet_handler))
        .route("/target-bouquets/selection", delete(delete_target_bouquet_handler))
        .route("/target-bouquets/channels", post(change_target_bouquet_channels))
}

#[derive(serde::Deserialize)]
struct TargetBouquetQuery {
    target: String,
}

async fn send_stream_event(
    tx: &tokio::sync::mpsc::Sender<TargetBouquetStreamEventDto>,
    event: TargetBouquetStreamEventDto,
) -> bool {
    tx.send(event).await.is_ok()
}

fn resolve_target_with_inputs(
    sources: &SourcesConfig,
    target_name: &str,
) -> Option<(Arc<ConfigTarget>, Vec<Arc<ConfigInput>>)> {
    sources.sources.iter().find_map(|source| {
        let target = source.targets.iter().find(|target| target.name == target_name)?;
        let inputs = source
            .inputs
            .iter()
            .filter_map(|input_name| sources.inputs.iter().find(|input| input.name == *input_name).cloned())
            .collect();
        Some((Arc::clone(target), inputs))
    })
}

async fn target_summary(state: &AppState, target_name: &str) -> Result<Option<TargetBouquetStatusDto>, TuliproxError> {
    let sources = state.app_config.sources.load();
    let target = sources.get_target_by_name(target_name).cloned();
    drop(sources);
    let Some(target) = target else { return Ok(None) };
    let bouquet = tuliprox_repository::load_target_bouquet(&state.app_config, &target.name).await?;
    let active_bouquet = bouquet.as_ref().filter(|value| !value.is_unrestricted());
    Ok(Some(TargetBouquetStatusDto {
        name: target.name.clone(),
        mode: active_bouquet.map(|value| value.bouquet.mode),
        group_count: active_bouquet.map_or(0, |value| {
            [&value.bouquet.groups.live, &value.bouquet.groups.vod, &value.bouquet.groups.series]
                .into_iter()
                .flatten()
                .map(Vec::len)
                .sum()
        }),
        channel_count: active_bouquet.map_or(0, |value| value.bouquet.channel_count()),
    }))
}

async fn stream_input_clusters(
    tx: &tokio::sync::mpsc::Sender<TargetBouquetStreamEventDto>,
    state: &AppState,
    input: &ConfigInput,
    storage_dir: &str,
) -> bool {
    if !send_stream_event(tx, TargetBouquetStreamEventDto::InputStarted { input: input.name.to_string() }).await {
        return false;
    }

    let input_storage = tuliprox_repository::build_input_storage_path(&input.name, storage_dir);
    let clusters = [
        (XtreamCluster::Live, !input.has_flag(ConfigInputFlags::SkipLive)),
        (XtreamCluster::Video, !input.has_flag(ConfigInputFlags::SkipVod)),
        (XtreamCluster::Series, !input.has_flag(ConfigInputFlags::SkipSeries)),
    ];

    let mut group_count = 0;
    let mut missing_clusters = Vec::new();
    for (cluster, enabled) in clusters {
        if !enabled {
            continue;
        }
        match tuliprox_repository::load_raw_group_catalog(
            &input_storage,
            &input.name,
            cluster,
            &state.app_config.file_locks,
        )
        .await
        {
            Ok(Some(cat)) => {
                if cat.groups.is_empty() {
                    let event = TargetBouquetStreamEventDto::InputChunk {
                        input: input.name.to_string(),
                        cluster,
                        groups: Vec::new(),
                        is_last_for_cluster: true,
                    };
                    if !send_stream_event(tx, event).await {
                        return false;
                    }
                } else {
                    let chunk_size = 500;
                    let total_groups = cat.groups.len();
                    let mut groups_iter = cat.groups.into_iter();
                    let mut sent = 0;
                    while sent < total_groups {
                        let take_count = chunk_size.min(total_groups - sent);
                        let chunk: Vec<String> = groups_iter.by_ref().take(take_count).collect();
                        sent += chunk.len();
                        group_count += chunk.len();
                        let event = TargetBouquetStreamEventDto::InputChunk {
                            input: input.name.to_string(),
                            cluster,
                            groups: chunk,
                            is_last_for_cluster: sent == total_groups,
                        };
                        if !send_stream_event(tx, event).await {
                            return false;
                        }
                        tokio::task::yield_now().await;
                    }
                }
            }
            Ok(None) => {
                missing_clusters.push(cluster);
            }
            Err(err) => {
                let event = TargetBouquetStreamEventDto::InputWarning {
                    input: input.name.to_string(),
                    message: format!(
                        "Failed to load raw group catalog for input '{}' ({}): {err}",
                        input.name,
                        cluster.as_ref(),
                    ),
                };
                if !send_stream_event(tx, event).await {
                    return false;
                }
            }
        }
    }

    if !missing_clusters.is_empty() {
        let cluster_labels = missing_clusters.iter().map(std::convert::AsRef::as_ref).collect::<Vec<_>>().join(", ");
        let event = TargetBouquetStreamEventDto::InputWarning {
            input: input.name.to_string(),
            message: format!(
                "Raw group catalog for input '{}' ({cluster_labels}) is not available. Please trigger a playlist update.",
                input.name
            ),
        };
        if !send_stream_event(tx, event).await {
            return false;
        }
    }

    send_stream_event(
        tx,
        TargetBouquetStreamEventDto::InputFinished { input: input.name.to_string(), groups: group_count },
    )
    .await
}

async fn get_target_bouquet_status(
    State(app_state): State<Arc<AppState>>,
    Query(query): Query<TargetBouquetQuery>,
) -> Response {
    let mut response = match target_summary(&app_state, &query.target).await {
        Ok(Some(target)) => Json(target).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": format!("Target '{}' not found", query.target) })),
        )
            .into_response(),
        Err(err) => {
            (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({ "error": err.to_string() }))).into_response()
        }
    };
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn get_target_bouquet_groups(
    State(app_state): State<Arc<AppState>>,
    Query(query): Query<TargetBouquetQuery>,
    ExtractAcceptHeader(accept): ExtractAcceptHeader,
) -> Response {
    let sources = app_state.app_config.sources.load();
    let Some((target, inputs)) = resolve_target_with_inputs(&sources, &query.target) else {
        return target_not_found(&query.target);
    };
    drop(sources);

    let (selection, selection_warning) =
        match tuliprox_repository::load_target_bouquet(&app_state.app_config, &target.name).await {
            Ok(bouquet) => (bouquet.map(|value| value.bouquet), None),
            Err(err) => (
                None,
                Some(format!(
                    "Stored target bouquet for '{}' could not be loaded: {err}. Reset or save it to replace the invalid configuration.",
                    target.name
                )),
            ),
        };
    let target_name = target.name.clone();

    let (tx, rx) = tokio::sync::mpsc::channel(64);
    let state = Arc::clone(&app_state);
    tokio::spawn(async move {
        if !send_stream_event(&tx, TargetBouquetStreamEventDto::Selection { bouquet: selection }).await {
            return;
        }
        if let Some(message) = selection_warning {
            let warning = TargetBouquetStreamEventDto::InputWarning { input: target_name, message };
            if !send_stream_event(&tx, warning).await {
                return;
            }
        }
        let storage_dir = state.app_config.config.load().storage_dir.clone();
        for input in inputs {
            if !stream_input_clusters(&tx, &state, &input, &storage_dir).await {
                return;
            }
        }
        let _ = send_stream_event(&tx, TargetBouquetStreamEventDto::Complete).await;
    });

    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    let mut response = stream_json_or_bin_response_stream(accept.as_deref(), stream);
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn save_target_bouquet_handler(
    State(app_state): State<Arc<AppState>>,
    Query(query): Query<TargetBouquetQuery>,
    Json(mut bouquet): Json<SaveTargetBouquetDto>,
) -> Response {
    let sources = app_state.app_config.sources.load();
    let Some((target, inputs)) = resolve_target_with_inputs(&sources, &query.target) else {
        return target_not_found(&query.target);
    };
    let aliases = InputAliasMap::from_inputs(&sources.inputs);
    drop(sources);
    if let Some(channels) = bouquet.channels.take() {
        match channels_by_parent(channels, &inputs, &aliases) {
            Ok(channels) => bouquet.channels = Some(channels),
            Err(input) => return unknown_input(&target.name, &input),
        }
    }

    let saved = tuliprox_repository::update_target_bouquet(&app_state.app_config, &target.name, |stored| {
        let SaveTargetBouquetDto { mode, groups, channels, base } = bouquet;
        if let Some(mut base) = base {
            if let Ok(stored) = &stored {
                let mut stored = stored.clone().unwrap_or_default();
                stored.canonicalize();
                if channels.is_none() {
                    // The stored channels stay, so only the rest can get lost.
                    base.channels.clone_from(&stored.channels);
                }
                base.canonicalize();
                if stored != base {
                    return Err(BouquetChangeError::Refused(
                        "The bouquet of this target changed since it was loaded. Reload before saving",
                    ));
                }
            }
        }
        // A stored file that can not be read is replaced, the editor says so.
        let channels =
            channels.unwrap_or_else(|| stored.ok().flatten().map(|stored| stored.channels).unwrap_or_default());
        if mode == TargetBouquetMode::Blacklist && !channels.is_empty() {
            return Err(BouquetChangeError::Refused(
                "This target has single channels. Remove them before you change to the mode 'blacklist'",
            ));
        }
        Ok(TargetBouquetDto { mode, groups, channels })
    });
    match saved.await {
        Ok(_) => (StatusCode::OK, Json(serde_json::json!({ "status": "ok" }))).into_response(),
        Err(err) => err.into_response(),
    }
}

/// Why a change of a bouquet did not happen.
enum BouquetChangeError {
    /// The change does not fit the stored bouquet.
    Refused(&'static str),
    Storage(TuliproxError),
}

impl From<TuliproxError> for BouquetChangeError {
    fn from(err: TuliproxError) -> Self { Self::Storage(err) }
}

impl IntoResponse for BouquetChangeError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::Refused(reason) => (StatusCode::CONFLICT, reason.to_string()),
            Self::Storage(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        };
        (status, Json(serde_json::json!({ "error": message }))).into_response()
    }
}

/// Files the channels under the parent of their account. `Err` names an input the target does not have.
fn channels_by_parent(
    channels: BTreeMap<String, ChosenChannelsDto>,
    inputs: &[Arc<ConfigInput>],
    aliases: &InputAliasMap,
) -> Result<BTreeMap<String, ChosenChannelsDto>, String> {
    let mut by_parent: BTreeMap<String, ChosenChannelsDto> = BTreeMap::new();
    for (input, mut chosen) in channels {
        let parent = aliases.parent_of(&input).unwrap_or(&input);
        if !inputs.iter().any(|known| known.name.as_ref() == parent) {
            return Err(input);
        }
        let known = by_parent.entry(parent.to_string()).or_default();
        for kind in OverrideItemKind::ALL {
            let named = std::mem::take(chosen.of_kind_mut(kind));
            known.of_kind_mut(kind).extend(named.into_iter().filter_map(|(id, name)| {
                (!id.trim().is_empty()).then(|| (id, name.trim().chars().take(MAX_CHANNEL_NAME_CHARS).collect()))
            }));
        }
    }
    Ok(by_parent)
}

/// Files removals under the parent of their account. A request can name an input and its alias, so the ids merge.
fn remove_by_parent(
    remove: BTreeMap<String, ChosenChannelsDto>,
    aliases: &InputAliasMap,
) -> BTreeMap<String, ChosenChannelsDto> {
    let mut by_parent: BTreeMap<String, ChosenChannelsDto> = BTreeMap::new();
    for (input, mut chosen) in remove {
        let parent = aliases.parent_of(&input).map_or_else(|| input.clone(), str::to_string);
        let known = by_parent.entry(parent).or_default();
        for kind in OverrideItemKind::ALL {
            let named = std::mem::take(chosen.of_kind_mut(kind));
            known.of_kind_mut(kind).extend(named);
        }
    }
    by_parent
}

fn unknown_input(target: &str, input: &str) -> Response {
    let message = format!("Target '{target}' has no input '{input}'");
    (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "error": message }))).into_response()
}

async fn change_target_bouquet_channels(
    State(app_state): State<Arc<AppState>>,
    Query(query): Query<TargetBouquetQuery>,
    Json(mut change): Json<ChangeBouquetChannelsDto>,
) -> Response {
    let sources = app_state.app_config.sources.load();
    let Some((target, inputs)) = resolve_target_with_inputs(&sources, &query.target) else {
        return target_not_found(&query.target);
    };
    let aliases = InputAliasMap::from_inputs(&sources.inputs);
    drop(sources);

    match channels_by_parent(change.add, &inputs, &aliases) {
        Ok(add) => change.add = add,
        Err(input) => return unknown_input(&target.name, &input),
    }
    // Channels of an input that the target lost can still be removed, by the name they are stored under.
    change.remove = remove_by_parent(change.remove, &aliases);

    let saved = tuliprox_repository::update_target_bouquet(&app_state.app_config, &target.name, |stored| {
        let mut bouquet = stored?.unwrap_or_default();
        bouquet.change_channels(change).map_err(BouquetChangeError::Refused)?;
        Ok::<_, BouquetChangeError>(bouquet)
    });
    match saved.await {
        Ok(bouquet) => Json(bouquet).into_response(),
        Err(err) => err.into_response(),
    }
}

/// The single channels of a target, with those that their input no longer has marked.
async fn get_target_bouquet_channels(
    State(app_state): State<Arc<AppState>>,
    Query(query): Query<TargetBouquetQuery>,
) -> Response {
    let sources = app_state.app_config.sources.load();
    let Some((target, inputs)) = resolve_target_with_inputs(&sources, &query.target) else {
        return target_not_found(&query.target);
    };
    let aliases = InputAliasMap::from_inputs(&sources.inputs);
    drop(sources);
    let stored = match tuliprox_repository::load_target_bouquet(&app_state.app_config, &target.name).await {
        Ok(stored) => stored.map(|file| file.bouquet.channels).unwrap_or_default(),
        Err(err) => return BouquetChangeError::Storage(err).into_response(),
    };

    let mut channels = Vec::new();
    for (input_name, chosen) in stored {
        let parent = inputs.iter().find(|input| input.name.as_ref() == input_name);
        let inventory = match parent {
            Some(input) => super::v1_api_playlist::stored_item_keys(&app_state, input, &aliases).await,
            None => None,
        };
        for kind in OverrideItemKind::ALL {
            for (id, name) in chosen.of_kind(kind) {
                // The target can not get anything from an input that it no longer has.
                let state = match parent {
                    Some(_) => super::v1_api_playlist::stored_item_state(inventory.as_ref(), kind, id),
                    None => OverrideEntryState::Orphaned,
                };
                let (input, id, name) = (input_name.clone(), id.clone(), name.clone());
                channels.push(ChosenChannelDto { input, kind, id, name, state });
            }
        }
    }
    let mut response = Json(channels).into_response();
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn target_not_found(target: &str) -> Response {
    (StatusCode::NOT_FOUND, Json(serde_json::json!({ "error": format!("Target '{target}' not found") })))
        .into_response()
}

async fn delete_target_bouquet_handler(
    State(app_state): State<Arc<AppState>>,
    Query(query): Query<TargetBouquetQuery>,
) -> Response {
    let sources = app_state.app_config.sources.load();
    let Some(target) = sources.get_target_by_name(&query.target) else {
        return target_not_found(&query.target);
    };

    match tuliprox_repository::delete_target_bouquet(&app_state.app_config, &target.name).await {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "status": "ok" }))).into_response(),
        Err(err) => {
            (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({ "error": err.to_string() }))).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::model::create_test_app_state;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use http_body_util::BodyExt;
    use shared::model::{
        ConfigInputDto, ConfigSourceDto, ConfigTargetDto, PlaylistClusterBouquetDto, SourcesConfigDto,
        TargetBouquetMode,
    };
    use std::sync::Arc;
    use tempfile::TempDir;
    use tower::ServiceExt;
    use tuliprox_core::model::{Config, SourcesConfig};

    fn test_config_with_sources(temp_dir: &TempDir) -> (Config, SourcesConfig) {
        let config = Config { storage_dir: temp_dir.path().to_string_lossy().to_string(), ..Config::default() };

        let sources_dto = SourcesConfigDto {
            inputs: vec![
                ConfigInputDto {
                    name: "provider1".to_string().into(),
                    url: "http://localhost:8080/playlist.m3u".to_string(),
                    ..Default::default()
                },
                ConfigInputDto {
                    name: "unconnected".to_string().into(),
                    url: "http://localhost:8080/unconnected.m3u".to_string(),
                    ..Default::default()
                },
            ],
            sources: vec![ConfigSourceDto {
                inputs: vec!["provider1".to_string().into()],
                targets: vec![ConfigTargetDto { name: "living_room".to_string(), ..Default::default() }],
            }],
            ..Default::default()
        };
        let sources_config = SourcesConfig::try_from(&sources_dto).unwrap();
        (config, sources_config)
    }

    fn setup_test_app_state(temp_dir: &TempDir) -> Arc<AppState> {
        let (config, sources) = test_config_with_sources(temp_dir);
        let app_state = create_test_app_state(config);
        app_state.app_config.sources.store(Arc::new(sources));
        app_state.app_config.paths.store(Arc::new(shared::model::ConfigPaths {
            home_path: String::new(),
            config_path: temp_dir.path().to_string_lossy().to_string(),
            storage_path: temp_dir.path().to_string_lossy().to_string(),
            config_file_path: String::new(),
            sources_file_path: String::new(),
            mapping_file_path: None,
            mapping_files_used: None,
            template_file_path: None,
            template_files_used: None,
            failover_file_path: None,
            api_proxy_file_path: String::new(),
            custom_stream_response_path: None,
        }));
        app_state
    }

    #[tokio::test]
    async fn target_bouquets_crud_lifecycle() {
        let temp_dir = TempDir::new().unwrap();
        let app_state = setup_test_app_state(&temp_dir);

        let router = target_bouquet_api_register_unprotected().with_state(Arc::clone(&app_state));

        // An unconfigured target starts without a restricted selection.
        let req = Request::builder()
            .method("GET")
            .uri("/target-bouquets/groups?target=living_room")
            .body(Body::empty())
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let events: Vec<TargetBouquetStreamEventDto> = serde_json::from_slice(&body).unwrap();
        assert!(matches!(events.first(), Some(TargetBouquetStreamEventDto::Selection { bouquet: None })));

        // Persist a restricted selection.
        let bouquet_dto = TargetBouquetDto::new(
            TargetBouquetMode::Blacklist,
            PlaylistClusterBouquetDto { live: Some(vec!["News".to_string()]), vod: None, series: None },
        );
        let req = Request::builder()
            .method("PUT")
            .uri("/target-bouquets/selection?target=living_room")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&bouquet_dto).unwrap()))
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // The lightweight target summary exposes the mode and selected group count for the target editor.
        let req = Request::builder()
            .method("GET")
            .uri("/target-bouquets/status?target=living_room")
            .body(Body::empty())
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let target: TargetBouquetStatusDto = serde_json::from_slice(&body).unwrap();
        assert_eq!(target.mode, Some(TargetBouquetMode::Blacklist));
        assert_eq!(target.group_count, 1);

        // Subsequent reads expose the persisted selection.
        let req = Request::builder()
            .method("GET")
            .uri("/target-bouquets/groups?target=living_room")
            .body(Body::empty())
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let events: Vec<TargetBouquetStreamEventDto> = serde_json::from_slice(&body).unwrap();
        assert!(matches!(
            events.first(),
            Some(TargetBouquetStreamEventDto::Selection { bouquet: Some(bouquet) })
                if bouquet.mode == TargetBouquetMode::Blacklist
                    && bouquet.groups.live == Some(vec!["News".to_string()])
        ));

        // Reset the selection.
        let req = Request::builder()
            .method("DELETE")
            .uri("/target-bouquets/selection?target=living_room")
            .body(Body::empty())
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Reset restores the unrestricted state.
        let req = Request::builder()
            .method("GET")
            .uri("/target-bouquets/groups?target=living_room")
            .body(Body::empty())
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let events: Vec<TargetBouquetStreamEventDto> = serde_json::from_slice(&body).unwrap();
        assert!(matches!(events.first(), Some(TargetBouquetStreamEventDto::Selection { bouquet: None })));
    }

    async fn call(router: &Router, method: &str, path: &str, body: Option<serde_json::Value>) -> (StatusCode, String) {
        let request = Request::builder()
            .method(method)
            .uri(format!("/target-bouquets/{path}?target=living_room"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn single_channels_are_changed_one_by_one_and_survive_a_save_of_the_groups() {
        use serde_json::json;
        let temp_dir = TempDir::new().unwrap();
        let app_state = setup_test_app_state(&temp_dir);
        let router = target_bouquet_api_register_unprotected().with_state(Arc::clone(&app_state));
        let live = |ids: serde_json::Value| json!({ "provider1": { "live": ids } });

        let (status, _) = call(&router, "POST", "channels", Some(json!({ "add": live(json!({ "7": "One" })) }))).await;
        assert_eq!(status, StatusCode::CONFLICT, "everything is published, one more channel would leave the rest out");
        let unknown = json!({ "replace": true, "add": { "unconnected": { "live": { "7": "One" } } } });
        assert_eq!(call(&router, "POST", "channels", Some(unknown)).await.0, StatusCode::BAD_REQUEST);

        let choose = json!({ "replace": true, "add": live(json!({ "7": " One ", " ": "blank" })) });
        assert_eq!(call(&router, "POST", "channels", Some(choose)).await.0, StatusCode::OK);
        let add = |id: &str| json!({ "add": live(json!({ id: "Next" })) });
        let (first, second) = tokio::join!(
            call(&router, "POST", "channels", Some(add("8"))),
            call(&router, "POST", "channels", Some(add("9")))
        );
        assert_eq!((first.0, second.0), (StatusCode::OK, StatusCode::OK));

        let groups = json!({ "mode": "whitelist", "groups": { "live": ["News"], "vod": null, "series": null } });
        assert_eq!(call(&router, "PUT", "selection", Some(groups.clone())).await.0, StatusCode::OK);
        let blacklist = json!({ "mode": "blacklist", "groups": groups["groups"] });
        assert_eq!(call(&router, "PUT", "selection", Some(blacklist)).await.0, StatusCode::CONFLICT);

        let (status, body) = call(&router, "GET", "channels", None).await;
        assert_eq!(status, StatusCode::OK);
        let channels: Vec<ChosenChannelDto> = serde_json::from_str(&body).unwrap();
        let found: Vec<_> = channels.iter().map(|channel| (channel.id.as_str(), channel.name.as_str())).collect();
        assert_eq!(found, [("7", "One"), ("8", "Next"), ("9", "Next")]);
        assert!(channels.iter().all(|channel| channel.state == OverrideEntryState::Unknown), "no playlist is stored");

        let stored = tuliprox_repository::load_target_bouquet(&app_state.app_config, "living_room").await.unwrap();
        assert_eq!(stored.unwrap().bouquet.groups.live, Some(vec!["News".to_string()]));

        let mut unknown = groups.clone();
        unknown["channels"] = json!({ "unconnected": { "live": { "7": "One" } } });
        assert_eq!(call(&router, "PUT", "selection", Some(unknown)).await.0, StatusCode::BAD_REQUEST);

        let remove = json!({ "remove": live(json!({ "7": "", "8": "", "9": "" })) });
        assert_eq!(
            call(&router, "POST", "channels", Some(remove)).await.0,
            StatusCode::OK,
            "the group is still chosen"
        );
        assert_eq!(call(&router, "GET", "channels", None).await.1, "[]");
    }

    #[test]
    fn removals_of_an_input_and_its_alias_are_merged() {
        use shared::model::ConfigInputAliasDto;
        use std::collections::BTreeMap;
        use tuliprox_core::model::{ConfigInput, ConfigInputAlias};

        let alias = ConfigInputAlias::from(&ConfigInputAliasDto {
            name: "second".into(),
            url: "http://q.invalid".into(),
            ..Default::default()
        });
        let first = Arc::new(ConfigInput { name: "first".into(), aliases: Some(vec![alias]), ..Default::default() });
        let aliases = InputAliasMap::from_inputs(&[first]);
        let chosen = |id: &str| ChosenChannelsDto {
            live: BTreeMap::from([(id.to_string(), String::new())]),
            ..Default::default()
        };
        let remove = BTreeMap::from([("first".to_string(), chosen("1")), ("second".to_string(), chosen("2"))]);

        let merged = remove_by_parent(remove, &aliases);

        assert_eq!(merged.keys().collect::<Vec<_>>(), vec!["first"]);
        assert_eq!(merged["first"].live.keys().collect::<Vec<_>>(), vec!["1", "2"]);
    }

    #[tokio::test]
    async fn channel_ids_are_stored_as_sent() {
        use serde_json::json;
        let temp_dir = TempDir::new().unwrap();
        let app_state = setup_test_app_state(&temp_dir);
        let router = target_bouquet_api_register_unprotected().with_state(Arc::clone(&app_state));

        let choose = json!({ "replace": true, "add": { "provider1": { "live": { " 7 ": "One", " ": "blank" } } } });
        assert_eq!(call(&router, "POST", "channels", Some(choose)).await.0, StatusCode::OK);

        let (status, body) = call(&router, "GET", "channels", None).await;
        assert_eq!(status, StatusCode::OK);
        let channels: Vec<ChosenChannelDto> = serde_json::from_str(&body).unwrap();
        let found: Vec<_> = channels.iter().map(|channel| (channel.id.as_str(), channel.name.as_str())).collect();
        assert_eq!(found, [(" 7 ", "One")]);
    }

    #[tokio::test]
    async fn a_save_over_a_newer_selection_is_refused() {
        use serde_json::json;
        let temp_dir = TempDir::new().unwrap();
        let app_state = setup_test_app_state(&temp_dir);
        let router = target_bouquet_api_register_unprotected().with_state(Arc::clone(&app_state));
        let live = |ids: serde_json::Value| json!({ "provider1": { "live": ids } });

        let choose = json!({ "replace": true, "add": live(json!({ "7": "One" })) });
        assert_eq!(call(&router, "POST", "channels", Some(choose)).await.0, StatusCode::OK);
        let loaded = tuliprox_repository::load_target_bouquet(&app_state.app_config, "living_room")
            .await
            .unwrap()
            .unwrap()
            .bouquet;
        let add = json!({ "add": live(json!({ "8": "Next" })) });
        assert_eq!(call(&router, "POST", "channels", Some(add)).await.0, StatusCode::OK);

        let everything = json!({ "live": null, "vod": null, "series": null });
        let before_choice = json!({ "mode": "whitelist", "groups": everything.clone() });
        let stale = json!({ "mode": "whitelist", "groups": everything, "base": before_choice });
        assert_eq!(call(&router, "PUT", "selection", Some(stale)).await.0, StatusCode::CONFLICT);

        let groups = json!({ "live": ["News"], "vod": null, "series": null });
        let stored = tuliprox_repository::load_target_bouquet(&app_state.app_config, "living_room")
            .await
            .unwrap()
            .unwrap()
            .bouquet;
        assert_eq!(stored.groups.live, Some(Vec::new()));
        assert_eq!(stored.channels["provider1"].live.keys().collect::<Vec<_>>(), vec!["7", "8"]);

        // Another channel since the load is no conflict, the save does not touch the channels.
        let with_channels = json!({ "mode": "whitelist", "groups": groups.clone(), "channels": {},
            "base": serde_json::to_value(&loaded).unwrap() });
        assert_eq!(call(&router, "PUT", "selection", Some(with_channels)).await.0, StatusCode::CONFLICT);
        let fresh = json!({ "mode": "whitelist", "groups": groups, "base": serde_json::to_value(&loaded).unwrap() });
        assert_eq!(call(&router, "PUT", "selection", Some(fresh)).await.0, StatusCode::OK);
        let stored = tuliprox_repository::load_target_bouquet(&app_state.app_config, "living_room")
            .await
            .unwrap()
            .unwrap()
            .bouquet;
        assert_eq!(stored.groups.live, Some(vec!["News".to_string()]));
        assert_eq!(stored.channels["provider1"].live.keys().collect::<Vec<_>>(), vec!["7", "8"]);
    }

    #[tokio::test]
    async fn invalid_saved_bouquet_keeps_the_editor_available_for_recovery() {
        let temp_dir = TempDir::new().unwrap();
        let app_state = setup_test_app_state(&temp_dir);
        let bouquet_path = tuliprox_repository::target_bouquet_path(temp_dir.path(), "living_room");
        tokio::fs::create_dir_all(bouquet_path.parent().unwrap()).await.unwrap();
        tokio::fs::write(bouquet_path, "version: 1\ntarget: living_room\ngroups:\n  live:\n    - News\n")
            .await
            .unwrap();

        let router = target_bouquet_api_register_unprotected().with_state(app_state);
        let request = Request::builder()
            .method("GET")
            .uri("/target-bouquets/groups?target=living_room")
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let events: Vec<TargetBouquetStreamEventDto> = serde_json::from_slice(&body).unwrap();
        assert!(matches!(events.first(), Some(TargetBouquetStreamEventDto::Selection { bouquet: None })));
        assert!(events.iter().any(|event| matches!(
            event,
            TargetBouquetStreamEventDto::InputWarning { input, message }
                if input == "living_room"
                    && message.contains("could not be loaded")
                    && message.contains("Reset or save")
        )));
    }

    #[tokio::test]
    async fn target_bouquet_group_stream_contains_only_target_inputs() {
        let temp_dir = TempDir::new().unwrap();
        let app_state = setup_test_app_state(&temp_dir);

        // Publish catalog for provider1 Live
        let input_storage =
            tuliprox_repository::build_input_storage_path("provider1", temp_dir.path().to_str().unwrap());
        tokio::fs::create_dir_all(&input_storage).await.unwrap();
        tuliprox_repository::publish_raw_group_catalog(
            &input_storage,
            "provider1",
            XtreamCluster::Live,
            vec!["Sports".to_string(), "News".to_string()],
            &app_state.app_config.file_locks,
        )
        .await
        .unwrap();
        let unconnected_storage =
            tuliprox_repository::build_input_storage_path("unconnected", temp_dir.path().to_str().unwrap());
        tokio::fs::create_dir_all(&unconnected_storage).await.unwrap();
        tuliprox_repository::publish_raw_group_catalog(
            &unconnected_storage,
            "unconnected",
            XtreamCluster::Live,
            vec!["Must not leak".to_string()],
            &app_state.app_config.file_locks,
        )
        .await
        .unwrap();

        let router = target_bouquet_api_register_unprotected().with_state(Arc::clone(&app_state));

        let req = Request::builder()
            .method("GET")
            .uri("/target-bouquets/status?target=living_room")
            .body(Body::empty())
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let target: TargetBouquetStatusDto = serde_json::from_slice(&body).unwrap();
        assert_eq!(target.name, "living_room");
        assert_eq!(target.mode, None);
        assert_eq!(target.group_count, 0);

        let req = Request::builder()
            .method("GET")
            .uri("/target-bouquets/groups?target=living_room")
            .body(Body::empty())
            .unwrap();
        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(axum::http::header::CONTENT_TYPE).unwrap(), shared::utils::CONTENT_TYPE_JSON);
        assert_eq!(resp.headers().get(axum::http::header::CACHE_CONTROL).unwrap(), "no-store");

        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let events: Vec<TargetBouquetStreamEventDto> = serde_json::from_slice(&body).unwrap();
        assert!(!events.iter().any(|event| match event {
            TargetBouquetStreamEventDto::InputStarted { input }
            | TargetBouquetStreamEventDto::InputFinished { input, .. }
            | TargetBouquetStreamEventDto::InputWarning { input, .. }
            | TargetBouquetStreamEventDto::InputChunk { input, .. } => input == "unconnected",
            _ => false,
        }));
        assert!(matches!(events.first(), Some(TargetBouquetStreamEventDto::Selection { bouquet: None })));
        let chunk = events
            .iter()
            .find(|event| matches!(event, TargetBouquetStreamEventDto::InputChunk { .. }))
            .expect("live input chunk");
        match chunk {
            TargetBouquetStreamEventDto::InputChunk { input, cluster, groups, is_last_for_cluster } => {
                assert_eq!(input, "provider1");
                assert_eq!(*cluster, XtreamCluster::Live);
                assert_eq!(groups, &vec!["News".to_string(), "Sports".to_string()]);
                assert!(is_last_for_cluster);
            }
            _ => panic!("Expected InputChunk event"),
        }
        let warning = events
            .iter()
            .find(|event| matches!(event, TargetBouquetStreamEventDto::InputWarning { .. }))
            .expect("grouped vod/series warning");
        match warning {
            TargetBouquetStreamEventDto::InputWarning { input, message } => {
                assert_eq!(input, "provider1");
                assert_eq!(
                    message,
                    "Raw group catalog for input 'provider1' (video, series) is not available. Please trigger a playlist update."
                );
            }
            _ => panic!("Expected InputWarning event"),
        }
        assert!(matches!(events.last(), Some(TargetBouquetStreamEventDto::Complete)));
    }
}
