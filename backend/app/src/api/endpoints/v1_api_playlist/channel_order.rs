//! Playlist Explorer channel order of one target group.
//!
//! The order is stored in its own file per target below the override directory, keyed by the
//! canonical override identity of each channel. A save runs read, revision check, merge and
//! write as one critical section under the per-path lock of the repository, so two concurrent
//! saves produce exactly one success and one `409`. Stored entries the request does not contain
//! stay behind the entry they followed before; an empty save removes the group order.

use super::recording::find_target_by_name;
use crate::{api::model::AppState, model::ConfigTarget};
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use log::error;
use serde::Deserialize;
use shared::model::{
    ChannelOrderDto, ChannelOrderEntryDto, ChannelOrderSaveRequest, ChannelOrderSaveResponse, FieldError,
    OverrideFieldErrorsDto, TargetGroupCluster, MAX_CHANNEL_ORDER_ENTRIES,
};
use std::{collections::HashSet, sync::Arc};
use tuliprox_core::model::InputAliasMap;
use tuliprox_repository::{ChannelOrderParseResult, ChannelOrderWriteError, OverrideRevision};

#[derive(Debug)]
enum ChannelOrderApiError {
    NotFound(String),
    /// `409`: the request cannot be applied to the file as it is now. Carries the current
    /// file revision so the client can reload and merge.
    Conflict {
        message: String,
        revision: String,
    },
    /// `422`: the request is well-formed but its entries are not storable.
    FieldErrors(Vec<FieldError>),
    Internal(String),
}

impl ChannelOrderApiError {
    fn internal(message: impl Into<String>) -> Self { Self::Internal(message.into()) }
}

impl IntoResponse for ChannelOrderApiError {
    fn into_response(self) -> Response {
        match self {
            Self::NotFound(message) => {
                (StatusCode::NOT_FOUND, axum::Json(serde_json::json!({ "error": message }))).into_response()
            }
            Self::Conflict { message, revision } => {
                (StatusCode::CONFLICT, axum::Json(serde_json::json!({ "error": message, "revision": revision })))
                    .into_response()
            }
            Self::FieldErrors(field_errors) => {
                (StatusCode::UNPROCESSABLE_ENTITY, axum::Json(OverrideFieldErrorsDto { field_errors })).into_response()
            }
            Self::Internal(message) => {
                error!("{message}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(serde_json::json!({ "error": "Internal error; see the server log" })),
                )
                    .into_response()
            }
        }
    }
}

fn ok_json<T: serde::Serialize>(value: T) -> Response { axum::Json(value).into_response() }

/// The configured target `name`; an unknown name answers `404` like every other playlist endpoint.
fn resolve_target(app_config: &crate::model::AppConfig, name: &str) -> Result<Arc<ConfigTarget>, ChannelOrderApiError> {
    find_target_by_name(app_config, name)
        .ok_or_else(|| ChannelOrderApiError::NotFound(format!("Unknown target '{name}'")))
}

/// Resolves every sent input name to its parent input, so the stored entries carry the frozen
/// parent identity. An unknown input name is stored as sent.
fn resolve_parents(app_state: &Arc<AppState>, channels: &[ChannelOrderEntryDto]) -> Vec<ChannelOrderEntryDto> {
    let sources = app_state.app_config.sources.load();
    let aliases = InputAliasMap::from_inputs(&sources.inputs);
    channels
        .iter()
        .map(|entry| {
            let mut resolved = entry.clone();
            resolved.input = aliases.parent_of(&entry.input).unwrap_or(&entry.input).to_string();
            resolved
        })
        .collect()
}

/// Validates the requested group and entries while preserving each entry exactly as resolved.
fn validate_channel_order(group: &str, channels: &[ChannelOrderEntryDto]) -> Result<(), Vec<FieldError>> {
    if channels.len() > MAX_CHANNEL_ORDER_ENTRIES {
        return Err(vec![FieldError::new("channels", "error.too_many_channels")]);
    }
    let mut errors = Vec::new();
    if group.trim().is_empty() {
        errors.push(FieldError::new("group", "error.empty_group_name"));
    }
    let mut seen: HashSet<&ChannelOrderEntryDto> = HashSet::with_capacity(channels.len());
    for entry in channels {
        if entry.input.trim().is_empty() {
            errors.push(FieldError::new("channels", "error.empty_input_name").with_entry(entry.id.clone()));
        } else if entry.id.trim().is_empty() {
            errors.push(FieldError::new("channels", "error.empty_channel_id").with_entry(entry.input.clone()));
        } else if !seen.insert(entry) {
            errors.push(FieldError::new("channels", "error.duplicate_channel").with_entry(entry.id.clone()));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct ChannelOrderQuery {
    target: String,
    cluster: TargetGroupCluster,
    group: String,
}

async fn read_channel_order(
    app_state: &Arc<AppState>,
    query: &ChannelOrderQuery,
) -> Result<ChannelOrderDto, ChannelOrderApiError> {
    resolve_target(&app_state.app_config, &query.target)?;
    let repo = app_state.channel_order_repository();
    let loaded = repo
        .load(&query.target)
        .await
        .map_err(|err| ChannelOrderApiError::internal(format!("Failed to read channel order file: {err}")))?;
    match loaded.parsed {
        ChannelOrderParseResult::Valid(file) => Ok(ChannelOrderDto {
            target: query.target.clone(),
            cluster: query.cluster,
            group: query.group.clone(),
            revision: loaded.revision.to_string(),
            channels: file.group_channels(query.cluster, &query.group),
        }),
        ChannelOrderParseResult::Malformed { error } => {
            Err(ChannelOrderApiError::internal(format!("Channel order file cannot be parsed: {error}")))
        }
        ChannelOrderParseResult::UnsupportedSchema { version } => {
            Err(ChannelOrderApiError::internal(format!("Unsupported channel order schema version: {version}")))
        }
    }
}

pub(super) async fn playlist_channel_order(
    State(app_state): State<Arc<AppState>>,
    Query(query): Query<ChannelOrderQuery>,
) -> Response {
    match read_channel_order(&app_state, &query).await {
        Ok(dto) => ok_json(dto),
        Err(err) => err.into_response(),
    }
}

async fn save_channel_order(
    app_state: &Arc<AppState>,
    request: ChannelOrderSaveRequest,
) -> Result<ChannelOrderSaveResponse, ChannelOrderApiError> {
    let channels = resolve_parents(app_state, &request.channels);
    validate_channel_order(&request.group, &channels).map_err(ChannelOrderApiError::FieldErrors)?;
    // A save of the sources removes the order files of deleted targets while it holds this lock, so a
    // target found here still exists when its order is written.
    let sources_file_path = app_state.app_config.paths.load().sources_file_path.clone();
    let _sources_lock = app_state.app_config.file_locks.read_lock(std::path::Path::new(&sources_file_path)).await;
    resolve_target(&app_state.app_config, &request.target)?;

    let repo = app_state.channel_order_repository();
    let base = OverrideRevision(request.base_revision.clone());
    match repo.save_group(&request.target, request.cluster, &request.group, &channels, &base).await {
        Ok(saved) => Ok(ChannelOrderSaveResponse { channels: saved.channels, revision: saved.revision.to_string() }),
        Err(ChannelOrderWriteError::Conflict { current }) => Err(ChannelOrderApiError::Conflict {
            message: "channel order file changed while the order was saved; reload and repeat the change".to_string(),
            revision: current.to_string(),
        }),
        Err(
            ChannelOrderWriteError::Malformed { current, .. }
            | ChannelOrderWriteError::UnsupportedSchema { current, .. },
        ) => Err(ChannelOrderApiError::Conflict {
            message: "channel order file cannot be read; correct or remove it, then retry".to_string(),
            revision: current.to_string(),
        }),
        Err(ChannelOrderWriteError::InvalidName(_)) => {
            Err(ChannelOrderApiError::FieldErrors(vec![FieldError::new("target", "error.invalid_target_name")]))
        }
        Err(err) => Err(ChannelOrderApiError::internal(format!("Failed to store the channel order: {err}"))),
    }
}

pub(super) async fn playlist_channel_order_save(
    State(app_state): State<Arc<AppState>>,
    axum::extract::Json(request): axum::extract::Json<ChannelOrderSaveRequest>,
) -> Response {
    match save_channel_order(&app_state, request).await {
        Ok(dto) => ok_json(dto),
        Err(err) => err.into_response(),
    }
}

#[cfg(test)]
mod tests {
    //! Tests of the channel-order API over the production router registrations.

    use super::super::routes::{v1_api_playlist_register_protected, v1_api_playlist_register_with_permissions};
    use crate::{
        api::model::{create_test_app_state, AppState},
        auth::create_jwt_web_user,
        model::{Config, SourcesConfig},
    };
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
        Router,
    };
    use serde_json::{json, Value};
    use shared::model::{ConfigPaths, Permission, UserId, WebAuthConfigDto, WebUiConfigDto, MAX_CHANNEL_ORDER_ENTRIES};
    use std::{path::PathBuf, sync::Arc};
    use tower::ServiceExt;
    use tuliprox_repository::OverrideRevision;

    const SOURCE_YML: &str = "\
inputs:
  - name: provider
    type: m3u
    url: http://provider.example/playlist.m3u
sources:
  - inputs: [provider]
    targets:
      - name: kids
        output:
          - type: m3u
            filename: kids.m3u
";

    struct Fixture {
        _dir: tempfile::TempDir,
        app_state: Arc<AppState>,
        router: Router,
        public_router: Router,
        reader: String,
        playlist_writer: String,
        source_writer: String,
    }

    fn config_paths(
        config_dir: &std::path::Path,
        storage_dir: &std::path::Path,
        source_path: &std::path::Path,
    ) -> ConfigPaths {
        ConfigPaths {
            home_path: String::new(),
            config_path: config_dir.to_string_lossy().into_owned(),
            storage_path: storage_dir.to_string_lossy().into_owned(),
            config_file_path: String::new(),
            sources_file_path: source_path.to_string_lossy().into_owned(),
            mapping_file_path: None,
            mapping_files_used: None,
            template_file_path: None,
            template_files_used: None,
            failover_file_path: None,
            api_proxy_file_path: String::new(),
            custom_stream_response_path: None,
        }
    }

    async fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().to_path_buf();
        let config_dir = root.join("config");
        let storage_dir = root.join("storage");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        std::fs::create_dir_all(&storage_dir).expect("storage dir");
        let source_path = config_dir.join("source.yml");
        std::fs::write(&source_path, SOURCE_YML).expect("source.yml written");

        let web_ui = WebUiConfigDto {
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "channel-order-test".to_owned(),
                secret: "channel-order-test-secret".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config {
            web_ui: Some((&web_ui).into()),
            storage_dir: storage_dir.to_string_lossy().into_owned(),
            ..Config::default()
        };
        let web_auth = config.web_ui.as_ref().and_then(|ui| ui.auth.as_ref()).expect("web auth");
        let token = |name: &str, permission: Permission| {
            create_jwt_web_user(web_auth, name, permission.into(), 0, UserId::from(format!("web:{name}").as_str()))
                .expect("jwt")
        };
        let reader = token("reader", Permission::PlaylistRead);
        let playlist_writer = token("playlist-writer", Permission::PlaylistWrite);
        let source_writer = token("source-writer", Permission::SourceWrite);

        let app_state = create_test_app_state(config);
        app_state.app_config.paths.store(Arc::new(config_paths(&config_dir, &storage_dir, &source_path)));
        let dto = crate::config_loader::read_sources_file_from_path_with_options(
            &source_path,
            crate::config_loader::ReadConfigOptions { resolve_env: false, include_computed: false },
            None,
            None,
        )
        .await
        .expect("prepared sources");
        app_state.app_config.sources.store(Arc::new(SourcesConfig::try_from(&dto).expect("runtime sources")));

        let router =
            v1_api_playlist_register_with_permissions(Router::new(), &app_state).with_state(Arc::clone(&app_state));
        let public_router = v1_api_playlist_register_protected(Router::new()).with_state(Arc::clone(&app_state));
        Fixture { _dir: dir, app_state, router, public_router, reader, playlist_writer, source_writer }
    }

    #[tokio::test]
    async fn a_save_waits_for_a_running_change_of_the_sources() {
        let fixture = fixture().await;
        let sources_path = PathBuf::from(&fixture.app_state.app_config.paths.load().sources_file_path);
        let request = super::ChannelOrderSaveRequest {
            target: "kids".to_string(),
            cluster: shared::model::TargetGroupCluster::Live,
            group: "News".to_string(),
            channels: vec![serde_json::from_value(entry("1")).expect("entry")],
            base_revision: String::new(),
        };
        // The change holds the lock until the target and its order file are gone.
        let change = fixture.app_state.app_config.file_locks.write_lock(&sources_path).await;
        let app_state = Arc::clone(&fixture.app_state);
        let save = tokio::spawn(async move { super::save_channel_order(&app_state, request).await });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!save.is_finished(), "the save must wait for the change");
        fixture.app_state.app_config.sources.store(Arc::new(SourcesConfig::default()));
        drop(change);

        assert!(save.await.expect("save task").is_err(), "the target is gone");
    }

    fn entry(id: &str) -> Value { json!({ "input": "provider", "kind": "live", "id": id }) }

    fn save_body(ids: &[&str], base_revision: &str) -> Value {
        json!({
            "target": "kids",
            "cluster": "live",
            "group": "News",
            "channels": ids.iter().map(|id| entry(id)).collect::<Vec<_>>(),
            "base_revision": base_revision,
        })
    }

    impl Fixture {
        async fn call_on(
            router: &Router,
            method: &str,
            uri: &str,
            token: Option<&str>,
            body: Option<Value>,
        ) -> (StatusCode, Value) {
            let mut request = Request::builder().method(method).uri(uri);
            if let Some(token) = token {
                request = request.header("Authorization", format!("Bearer {token}"));
            }
            let body = match body {
                Some(body) => {
                    request = request.header("content-type", "application/json");
                    Body::from(serde_json::to_vec(&body).expect("json body"))
                }
                None => Body::empty(),
            };
            let response = router.clone().oneshot(request.body(body).expect("request")).await.expect("response");
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 16 * 1024 * 1024).await.expect("body");
            (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
        }

        async fn call(&self, method: &str, uri: &str, token: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
            Self::call_on(&self.router, method, uri, token, body).await
        }

        async fn get(&self, uri: &str) -> (StatusCode, Value) { self.call("GET", uri, Some(&self.reader), None).await }

        async fn put(&self, body: Value) -> (StatusCode, Value) {
            self.call("PUT", "/playlist/channel_order", Some(&self.playlist_writer), Some(body)).await
        }

        fn order_file(&self) -> PathBuf {
            self.app_state.channel_order_repository().file_path("kids").expect("order file path")
        }

        async fn get_news(&self) -> (StatusCode, Value) {
            self.get("/playlist/channel_order?target=kids&cluster=live&group=News").await
        }
    }

    #[tokio::test]
    async fn put_stores_the_order_and_get_reads_it_back() {
        let fixture = fixture().await;
        let empty = OverrideRevision::empty().as_str().to_string();

        let (status, body) = fixture.put(save_body(&["c", "a"], &empty)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["channels"], json!([entry("c"), entry("a")]));
        let revision = body["revision"].as_str().expect("revision").to_string();
        assert_ne!(revision, empty);
        assert!(fixture.order_file().exists(), "the channel order file was written");

        let (status, body) = fixture.get_news().await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["channels"], json!([entry("c"), entry("a")]));
        assert_eq!(body["revision"], json!(revision));
    }

    #[tokio::test]
    async fn duplicate_entries_answer_422() {
        let fixture = fixture().await;
        let (status, body) = fixture.put(save_body(&["a", "b", "a"], OverrideRevision::empty().as_str())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["field_errors"][0]["field"], json!("channels"));
        assert_eq!(body["field_errors"][0]["message_key"], json!("error.duplicate_channel"));
        assert_eq!(body["field_errors"][0]["entry"], json!("a"));
        assert!(!fixture.order_file().exists(), "a rejected save must not write the file");
    }

    #[tokio::test]
    async fn too_many_entries_answer_422() {
        let fixture = fixture().await;
        let channels: Vec<Value> = (0..=MAX_CHANNEL_ORDER_ENTRIES).map(|index| entry(&index.to_string())).collect();
        let body = json!({
            "target": "kids",
            "cluster": "live",
            "group": "News",
            "channels": channels,
            "base_revision": OverrideRevision::empty().as_str(),
        });
        let (status, body) = fixture.put(body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["field_errors"].as_array().map(Vec::len), Some(1), "{body}");
        assert_eq!(body["field_errors"][0]["message_key"], json!("error.too_many_channels"));
    }

    #[tokio::test]
    async fn stale_base_revision_answers_409_with_the_current_revision() {
        let fixture = fixture().await;
        let (status, body) = fixture.put(save_body(&["a"], "bogus-revision")).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["revision"], json!(OverrideRevision::empty().as_str()));
        assert!(!fixture.order_file().exists());
    }

    #[tokio::test]
    async fn second_put_with_the_same_base_answers_409_after_the_first_landed() {
        let fixture = fixture().await;
        let base = OverrideRevision::empty().as_str().to_string();
        let (status_a, body_a) = Fixture::call_on(
            &fixture.router,
            "PUT",
            "/playlist/channel_order",
            Some(&fixture.playlist_writer),
            Some(save_body(&["a", "b"], &base)),
        )
        .await;
        // The second request runs after the first one landed, carrying the same stale base.
        let (status_b, body_b) = Fixture::call_on(
            &fixture.router,
            "PUT",
            "/playlist/channel_order",
            Some(&fixture.playlist_writer),
            Some(save_body(&["b", "a"], &base)),
        )
        .await;
        let mut statuses = [status_a, status_b];
        statuses.sort_by_key(StatusCode::as_u16);
        assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);

        let (winner_body, winner_ids) =
            if status_a == StatusCode::OK { (body_a, vec!["a", "b"]) } else { (body_b, vec!["b", "a"]) };
        let (status, body) = fixture.get_news().await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["revision"], winner_body["revision"]);
        assert_eq!(body["channels"], json!(winner_ids.iter().map(|id| entry(id)).collect::<Vec<_>>()));
    }

    #[tokio::test]
    async fn truly_concurrent_puts_give_one_success_and_one_conflict() {
        let fixture = fixture().await;
        let base = OverrideRevision::empty().as_str().to_string();
        let router_a = fixture.router.clone();
        let router_b = fixture.router.clone();
        let writer_a = fixture.playlist_writer.clone();
        let writer_b = fixture.playlist_writer.clone();
        let body_a = save_body(&["a", "b"], &base);
        let body_b = save_body(&["b", "a"], &base);
        let ((status_a, _), (status_b, _)) = tokio::join!(
            Fixture::call_on(&router_a, "PUT", "/playlist/channel_order", Some(&writer_a), Some(body_a)),
            Fixture::call_on(&router_b, "PUT", "/playlist/channel_order", Some(&writer_b), Some(body_b)),
        );
        let mut statuses = [status_a, status_b];
        statuses.sort_by_key(StatusCode::as_u16);
        assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);
    }

    #[tokio::test]
    async fn missing_channel_keeps_its_place_over_a_save() {
        let fixture = fixture().await;
        let (status, body) = fixture.put(save_body(&["a", "b", "c"], OverrideRevision::empty().as_str())).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let revision = body["revision"].as_str().expect("revision").to_string();

        let (status, body) = fixture.put(save_body(&["a", "c"], &revision)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["channels"], json!([entry("a"), entry("b"), entry("c")]));

        let (status, body) = fixture.get_news().await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["channels"], json!([entry("a"), entry("b"), entry("c")]));
    }

    #[tokio::test]
    async fn put_requires_playlist_write_and_get_playlist_read() {
        let fixture = fixture().await;
        let body = save_body(&["a"], OverrideRevision::empty().as_str());
        let (status, _) =
            fixture.call("PUT", "/playlist/channel_order", Some(&fixture.reader), Some(body.clone())).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) =
            fixture.call("PUT", "/playlist/channel_order", Some(&fixture.source_writer), Some(body)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "source write alone does not include the channel order");

        fixture.put(save_body(&["a"], OverrideRevision::empty().as_str())).await;
        let (status, _) = fixture
            .call(
                "GET",
                "/playlist/channel_order?target=kids&cluster=live&group=News",
                Some(&fixture.source_writer),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = fixture.get_news().await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn unknown_target_answers_not_found() {
        let fixture = fixture().await;
        let (status, _) = fixture.get("/playlist/channel_order?target=missing&cluster=live&group=News").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let mut body = save_body(&["a"], OverrideRevision::empty().as_str());
        body["target"] = json!("missing");
        let (status, _) = fixture.put(body).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn unreadable_file_save_answers_error_and_keeps_the_file() {
        let fixture = fixture().await;
        let path = fixture.order_file();
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        let garbage = b"groups: [unclosed\n";
        std::fs::write(&path, garbage).expect("garbage file");
        let garbage_revision = OverrideRevision::from_bytes(garbage).as_str().to_string();

        let (status, _) = fixture.get_news().await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);

        let (status, body) = fixture.put(save_body(&["a"], &garbage_revision)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["revision"], json!(garbage_revision));
        assert_eq!(std::fs::read(&path).expect("file"), garbage, "the unreadable file stays untouched");
    }

    #[tokio::test]
    async fn empty_save_deletes_the_group_and_the_file() {
        let fixture = fixture().await;
        let (status, body) = fixture.put(save_body(&["a"], OverrideRevision::empty().as_str())).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let revision = body["revision"].as_str().expect("revision").to_string();
        assert!(fixture.order_file().exists());

        let (status, body) = fixture.put(save_body(&[], &revision)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["channels"], json!([]));
        assert_eq!(body["revision"], json!(OverrideRevision::empty().as_str()));
        assert!(!fixture.order_file().exists(), "an empty order deletes the file");

        let (status, body) = fixture.get_news().await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["channels"], json!([]));
        assert_eq!(body["revision"], json!(OverrideRevision::empty().as_str()));
    }

    #[tokio::test]
    async fn the_protected_mount_answers_without_permissions() {
        let fixture = fixture().await;
        let (status, body) = Fixture::call_on(
            &fixture.public_router,
            "PUT",
            "/playlist/channel_order",
            Some(&fixture.playlist_writer),
            Some(save_body(&["a"], OverrideRevision::empty().as_str())),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}
