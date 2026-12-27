use crate::{
    api::{api_utils::serve_file, http_layers::create_cors_layer},
    auth::generate_password_from_input,
    config_loader::{
        read_api_proxy_file_with_templates, read_config_file_with_options, read_sources_file,
        sanitize_sources_for_persist,
    },
    model::validate_library_paths_from_dto,
    utils::{file_exists, get_default_web_root_path_for_home, read_templates_file, resolve_template_persist_file_path},
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    Router,
};
use core::fmt;
use log::{error, info, warn};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use serde_json::json;
use shared::{
    defaults::{default_kick_secs, DEFAULT_CUSTOM_STREAM_RESPONSE_PATH, DEFAULT_PORT, DEFAULT_STORAGE_DIR, USER_FILE},
    error::TuliproxError,
    foundation::prepare_templates,
    model::{
        ApiProxyConfigDto, ApiProxyServerInfoDto, AppConfigDto, ConfigApiDto, ConfigDto, ConfigPaths,
        CustomStreamResponseConfigDto, PatternTemplate, SourcesConfigDto, TemplateDefinitionDto, TokenResponse,
        WebAuthConfigDto, WebUiConfigDto, TOKEN_NO_AUTH,
    },
    utils::hex_encode,
};
use std::{
    collections::HashSet,
    io::ErrorKind,
    net::{SocketAddr, UdpSocket},
    path::{Component, Path as FsPath, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::{oneshot, Mutex, RwLock};
use tower_http::{
    compression::predicate::{DefaultPredicate, Predicate, SizeAbove},
    services::ServeDir,
};

const DEFAULT_SETUP_HOST: &str = "0.0.0.0";

#[derive(Clone, Serialize, Deserialize)]
pub struct SetupWebUserCredentialDto {
    pub username: String,
    pub password: String,
}

impl fmt::Debug for SetupWebUserCredentialDto {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SetupWebUserCredentialDto").field("username", &self.username).field("password", &"***").finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetupCompleteRequestDto {
    pub app_config: AppConfigDto,
    #[serde(default)]
    pub web_users: Vec<SetupWebUserCredentialDto>,
}

pub(super) struct SetupModeState {
    draft: Arc<RwLock<AppConfigDto>>,
    home_path: String,
    output_dir: PathBuf,
    config_file_path: PathBuf,
    source_file_path: PathBuf,
    api_proxy_file_path: PathBuf,
    user_file_path: PathBuf,
    web_dir: PathBuf,
    missing_files: Arc<Vec<String>>,
    completed: AtomicBool,
    shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
    source_test_lock: Arc<Mutex<()>>,
}

impl SetupModeState {
    pub(super) fn try_acquire_source_test(&self) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        Arc::clone(&self.source_test_lock).try_lock_owned().ok()
    }

    #[cfg(test)]
    pub(super) fn test_state(
        web_dir: PathBuf,
        output_dir: &FsPath,
        shutdown_tx: Option<oneshot::Sender<()>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            draft: Arc::new(RwLock::new(AppConfigDto::default())),
            home_path: output_dir.to_string_lossy().to_string(),
            output_dir: output_dir.to_path_buf(),
            config_file_path: output_dir.join("config.yml"),
            source_file_path: output_dir.join("source.yml"),
            api_proxy_file_path: output_dir.join("api-proxy.yml"),
            user_file_path: output_dir.join("user.txt"),
            web_dir,
            missing_files: Arc::new(Vec::new()),
            completed: AtomicBool::new(false),
            shutdown_tx: Mutex::new(shutdown_tx),
            source_test_lock: Arc::new(Mutex::new(())),
        })
    }
}

fn detect_machine_ip() -> Option<String> {
    let skip_ip_detect = std::env::var("SKIP_IP_DETECT")
        .ok()
        .map(|value| value.trim().to_ascii_lowercase())
        .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"));
    if skip_ip_detect {
        info!("Setup mode: SKIP_IP_DETECT is enabled, skipping UDP host IP detection");
        return None;
    }

    for target in ["1.1.1.1:80", "8.8.8.8:80", "9.9.9.9:80"] {
        let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else {
            continue;
        };
        if socket.connect(target).is_err() {
            continue;
        }
        let Ok(local_addr) = socket.local_addr() else {
            continue;
        };
        let ip = local_addr.ip();
        if ip.is_ipv4() && !ip.is_unspecified() && !ip.is_loopback() {
            return Some(ip.to_string());
        }
    }
    warn!("Setup mode: unable to detect machine IP via UDP probe targets (1.1.1.1:80, 8.8.8.8:80, 9.9.9.9:80)");
    None
}

fn default_setup_api_server_host() -> String {
    detect_machine_ip().unwrap_or_else(|| {
        warn!("Setup mode: falling back to 127.0.0.1 for default API server host");
        "127.0.0.1".to_string()
    })
}

fn parse_iana_timezone(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if value.parse::<chrono_tz::Tz>().is_ok() {
        Some(value.to_string())
    } else {
        None
    }
}

fn default_setup_timezone() -> String {
    if let Ok(tz) = std::env::var("TZ") {
        if let Some(valid_tz) = parse_iana_timezone(&tz) {
            return valid_tz;
        }
        let tz = tz.trim();
        if !tz.is_empty() {
            warn!("Setup mode: ignoring non-IANA TZ value '{tz}'");
        }
    }

    match iana_time_zone::get_timezone() {
        Ok(system_tz) => {
            if let Some(valid_tz) = parse_iana_timezone(&system_tz) {
                return valid_tz;
            }
            warn!("Setup mode: detected system timezone '{system_tz}' is not a valid IANA timezone");
        }
        Err(err) => {
            warn!("Setup mode: failed to resolve system timezone: {err}");
        }
    }

    "UTC".to_string()
}

fn create_default_api_proxy_server() -> ApiProxyServerInfoDto {
    ApiProxyServerInfoDto {
        name: "default".to_string(),
        protocol: "http".to_string(),
        host: default_setup_api_server_host(),
        port: Some(DEFAULT_PORT.to_string()),
        timezone: default_setup_timezone(),
        message: "Welcome to tuliprox".to_string(),
        path: None,
    }
}

fn create_default_config_dto(home_path: &str) -> ConfigDto {
    let auth = WebAuthConfigDto {
        issuer: "tuliprox".to_string(),
        secret: generate_web_auth_secret(),
        userfile: Some(USER_FILE.to_string()),
        ..WebAuthConfigDto::default()
    };

    let web_ui = WebUiConfigDto { auth: Some(auth), kick_secs: default_kick_secs(), ..WebUiConfigDto::default() };

    ConfigDto {
        api: ConfigApiDto {
            host: DEFAULT_SETUP_HOST.to_string(),
            port: DEFAULT_PORT,
            web_root: get_default_web_root_path_for_home(FsPath::new(home_path)).display().to_string(),
        },
        storage_dir: Some(DEFAULT_STORAGE_DIR.to_string()),
        custom_stream_response: CustomStreamResponseConfigDto {
            path: Some(DEFAULT_CUSTOM_STREAM_RESPONSE_PATH.to_string()),
            ..CustomStreamResponseConfigDto::default()
        },
        web_ui: Some(web_ui),
        ..ConfigDto::default()
    }
}

fn create_default_draft(home_path: &str) -> AppConfigDto {
    AppConfigDto {
        config: create_default_config_dto(home_path),
        sources: SourcesConfigDto::default(),
        mappings: None,
        templates: None,
        api_proxy: Some(default_api_proxy_config()),
        subsonic_enabled: false,
        music_enabled: false,
        library_directories: Vec::new(),
    }
}

async fn build_initial_draft(paths: &ConfigPaths) -> AppConfigDto {
    let mut draft = create_default_draft(paths.home_path.as_str());

    if file_exists(&paths.config_file_path) {
        match read_config_file_with_options(
            paths.config_file_path.as_str(),
            crate::config_loader::ReadConfigOptions { resolve_env: true, include_computed: false },
        ) {
            Ok(cfg) => draft.config = cfg,
            Err(err) => warn!("Setup mode: failed to load existing config.yml: {err}"),
        }
    }

    if file_exists(&paths.sources_file_path) {
        match read_sources_file(
            paths.sources_file_path.as_str(),
            false,
            false,
            draft.config.get_hdhr_device_overview().as_ref(),
            None,
        )
        .await
        {
            Ok(src) => draft.sources = src,
            Err(err) => warn!("Setup mode: failed to load existing source.yml: {err}"),
        }
    }

    if file_exists(&paths.api_proxy_file_path) {
        let template_path =
            resolve_template_persist_file_path(draft.config.template_path.as_deref(), &paths.config_path);
        let result = prepare_setup_validation_templates(&draft, &template_path).and_then(|templates| {
            read_api_proxy_file_with_templates(paths.api_proxy_file_path.as_str(), true, templates.as_deref())
        });
        match result {
            Ok(Some(api_proxy)) => draft.api_proxy = Some(api_proxy),
            Ok(None) => {}
            Err(err) => warn!("Setup mode: failed to load existing api-proxy.yml: {err}"),
        }
    }

    if draft.api_proxy.as_ref().is_some_and(|a| a.server.is_empty()) {
        draft.api_proxy = Some(default_api_proxy_config());
    }
    draft
}

fn generate_web_auth_secret() -> String {
    let secret: [u8; 32] = rand::rng().random();
    hex_encode(&secret).to_lowercase()
}

fn ensure_setup_defaults(config: &mut ConfigDto, home_path: &str) {
    if config.api.host.trim().is_empty() {
        config.api.host = DEFAULT_SETUP_HOST.to_string();
    }
    if config.api.port == 0 {
        config.api.port = DEFAULT_PORT;
    }
    if config.api.web_root.trim().is_empty() {
        config.api.web_root = get_default_web_root_path_for_home(FsPath::new(home_path)).display().to_string();
    }
    if config.storage_dir.as_ref().is_none_or(|dir| dir.trim().is_empty()) {
        config.storage_dir = Some(DEFAULT_STORAGE_DIR.to_string());
    }
    if config.custom_stream_response.path.as_ref().is_none_or(|path| path.trim().is_empty()) {
        config.custom_stream_response.path = Some(DEFAULT_CUSTOM_STREAM_RESPONSE_PATH.to_string());
    }

    if config.web_ui.is_none() {
        config.web_ui = Some(WebUiConfigDto::default());
    }
    if let Some(web_ui) = config.web_ui.as_mut() {
        if web_ui.auth.is_none() {
            web_ui.auth = Some(WebAuthConfigDto::default());
        }
        if let Some(auth) = web_ui.auth.as_mut() {
            auth.enabled = true;
            if auth.issuer.trim().is_empty() {
                auth.issuer = "tuliprox".to_string();
            }
            if auth.secret.trim().is_empty() {
                auth.secret = generate_web_auth_secret();
            }
            auth.userfile = Some(USER_FILE.to_string());
        }
    }
}

fn setup_bind_values(draft: &AppConfigDto, home_path: &str) -> (String, u16, PathBuf) {
    let host = if draft.config.api.host.trim().is_empty() {
        DEFAULT_SETUP_HOST.to_string()
    } else {
        draft.config.api.host.clone()
    };
    let port = if draft.config.api.port == 0 { DEFAULT_PORT } else { draft.config.api.port };
    let web_root = if draft.config.api.web_root.trim().is_empty() {
        get_default_web_root_path_for_home(FsPath::new(home_path))
    } else {
        PathBuf::from(&draft.config.api.web_root)
    };
    (host, port, web_root)
}

fn resolve_setup_web_dir(web_root: &FsPath, home_path: &str) -> Option<PathBuf> {
    if web_root.exists() && web_root.is_dir() {
        return Some(web_root.to_path_buf());
    }
    let fallback = get_default_web_root_path_for_home(FsPath::new(home_path));
    if fallback.exists() && fallback.is_dir() {
        return Some(fallback);
    }
    None
}

fn default_api_proxy_config() -> ApiProxyConfigDto {
    ApiProxyConfigDto { server: vec![create_default_api_proxy_server()], ..ApiProxyConfigDto::default() }
}

fn api_proxy_or_default(draft: &AppConfigDto) -> ApiProxyConfigDto {
    draft.api_proxy.clone().unwrap_or_else(default_api_proxy_config)
}

fn setup_templates_from_request(app_config: &AppConfigDto) -> Option<Vec<PatternTemplate>> {
    app_config
        .templates
        .as_ref()
        .and_then(|definition| (!definition.templates.is_empty()).then_some(definition.templates.clone()))
}

fn setup_templates_to_persist(app_config: &AppConfigDto) -> Option<TemplateDefinitionDto> {
    if let Some(templates) = setup_templates_from_request(app_config) {
        return Some(TemplateDefinitionDto { templates });
    }
    app_config
        .sources
        .templates
        .as_ref()
        .filter(|templates| !templates.is_empty())
        .map(|templates| TemplateDefinitionDto { templates: templates.clone() })
}

fn collect_setup_validation_templates(
    app_config: &AppConfigDto,
    template_file_path: &str,
) -> Result<Option<Vec<PatternTemplate>>, TuliproxError> {
    let mut merged_templates: Vec<PatternTemplate> = Vec::new();
    if let Some(templates) = setup_templates_from_request(app_config) {
        merged_templates.extend(templates);
    }

    if let Some((_, definition)) = read_templates_file(template_file_path, true)? {
        merged_templates.extend(definition.templates);
    }
    if let Some(templates) = app_config.sources.templates.as_ref() {
        merged_templates.extend(templates.clone());
    }
    if let Some(templates) = app_config.mappings.as_ref().and_then(|mappings| mappings.mappings.templates.as_ref()) {
        merged_templates.extend(templates.clone());
    }

    if merged_templates.is_empty() {
        Ok(None)
    } else {
        Ok(Some(merged_templates))
    }
}

fn prepare_setup_validation_templates(
    app_config: &AppConfigDto,
    template_file_path: &str,
) -> Result<Option<Vec<PatternTemplate>>, TuliproxError> {
    let Some(mut templates) = collect_setup_validation_templates(app_config, template_file_path)? else {
        return Ok(None);
    };
    prepare_templates(&mut templates)?;
    Ok(Some(templates))
}

async fn setup_healthcheck(State(state): State<Arc<SetupModeState>>) -> impl IntoResponse + Send {
    axum::Json(json!({
        "status": "setup",
        "mode": "setup",
        "missing_files": state.missing_files.as_ref(),
        "output_dir": state.output_dir.display().to_string()
    }))
    .into_response()
}

async fn setup_token() -> impl IntoResponse + Send {
    axum::Json(TokenResponse { token: TOKEN_NO_AUTH.to_string(), username: "setup".to_string() }).into_response()
}

async fn setup_token_refresh() -> impl IntoResponse + Send {
    axum::Json(TokenResponse { token: TOKEN_NO_AUTH.to_string(), username: "setup".to_string() }).into_response()
}

async fn setup_get_config(State(state): State<Arc<SetupModeState>>) -> impl IntoResponse + Send {
    let draft = state.draft.read().await.clone();
    axum::Json(draft).into_response()
}

async fn setup_get_api_proxy(State(state): State<Arc<SetupModeState>>) -> impl IntoResponse + Send {
    let draft = state.draft.read().await.clone();
    axum::Json(api_proxy_or_default(&draft)).into_response()
}

async fn setup_config_json(State(state): State<Arc<SetupModeState>>) -> impl IntoResponse + Send {
    let config_json_path = state.web_dir.join("config.json");
    match tokio::fs::read_to_string(&config_json_path).await {
        Ok(content) => {
            let mut json_data = match serde_json::from_str::<serde_json::Value>(&content) {
                Ok(json_data) => json_data,
                Err(err) => {
                    warn!(
                        "Setup mode: failed to parse config.json at {}: {err}. Falling back to empty object.",
                        config_json_path.display()
                    );
                    json!({})
                }
            };
            json_data["setupMode"] = json!(true);
            match serde_json::to_string(&json_data) {
                Ok(serialized) => {
                    return (
                        StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, mime::APPLICATION_JSON.as_ref())],
                        serialized,
                    )
                        .into_response();
                }
                Err(err) => {
                    error!("Setup mode: failed to serialize config.json: {err}");
                }
            }
        }
        Err(err) => {
            error!("Setup mode: failed to read config.json: {err}");
        }
    }
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

async fn setup_index(State(state): State<Arc<SetupModeState>>) -> impl IntoResponse + Send {
    serve_file(&state.web_dir.join("index.html"), mime::TEXT_HTML_UTF_8.to_string(), None).await.into_response()
}

async fn setup_root_file(
    Path(filename): Path<String>,
    State(state): State<Arc<SetupModeState>>,
) -> impl IntoResponse + Send {
    if filename.contains('/') || filename.contains('\\') {
        return StatusCode::NOT_FOUND.into_response();
    }

    let requested_path = FsPath::new(&filename);
    if requested_path
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
    {
        return StatusCode::NOT_FOUND.into_response();
    }

    let canonical_web_dir = match tokio::fs::canonicalize(&state.web_dir).await {
        Ok(path) => path,
        Err(err) => {
            error!("Setup mode: failed to canonicalize web root '{}': {err}", state.web_dir.display());
            return StatusCode::NOT_FOUND.into_response();
        }
    };

    let file_path = state.web_dir.join(&filename);
    match tokio::fs::canonicalize(&file_path).await {
        Ok(canonical_file_path) => {
            if !canonical_file_path.starts_with(&canonical_web_dir) {
                return StatusCode::NOT_FOUND.into_response();
            }
            if canonical_file_path.is_file() {
                let mime_type = mime_guess::from_path(&canonical_file_path).first_or_octet_stream().to_string();
                return serve_file(&canonical_file_path, mime_type, None).await.into_response();
            }
        }
        Err(err) if err.kind() != ErrorKind::NotFound => {
            warn!("Setup mode: failed to canonicalize requested file '{}': {err}", file_path.display());
        }
        Err(_) => {}
    }

    setup_index(State(state)).await.into_response()
}

async fn api_not_found() -> impl IntoResponse + Send { StatusCode::NOT_FOUND.into_response() }

enum SetupPersistWriteError {
    Serialize(String),
    Io(std::io::Error),
}

async fn persist_yaml_file<T: serde::Serialize>(file_path: &FsPath, payload: &T) -> Result<(), SetupPersistWriteError> {
    let mut content = String::new();
    let options = serde_saphyr::ser_options! {prefer_block_scalars: false};
    serde_saphyr::to_fmt_writer_with_options(&mut content, payload, options)
        .map_err(|err| SetupPersistWriteError::Serialize(err.to_string()))?;
    tokio::fs::write(file_path, content).await.map_err(SetupPersistWriteError::Io)
}

async fn ensure_parent_dir(file_path: &FsPath) -> std::io::Result<()> {
    if let Some(parent_dir) = file_path.parent() {
        tokio::fs::create_dir_all(parent_dir).await?;
    }
    Ok(())
}

fn setup_io_error_response(file_path: &FsPath, operation: &str, err: &std::io::Error) -> axum::response::Response {
    let (status, message) = if err.kind() == ErrorKind::PermissionDenied {
        error!("Setup mode: permission denied while trying to {operation} '{}': {err}", file_path.display());
        (StatusCode::FORBIDDEN, "Permission denied while accessing requested resource".to_string())
    } else {
        error!("Setup mode: failed to {operation} '{}': {err}", file_path.display());
        (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error".to_string())
    };

    (status, axum::Json(json!({ "error": message }))).into_response()
}

fn validate_web_users(users: &[SetupWebUserCredentialDto]) -> Result<Vec<(String, String)>, String> {
    if users.is_empty() {
        return Err("At least one WebUI user is required".to_string());
    }

    let mut usernames = HashSet::new();
    let mut normalized = Vec::with_capacity(users.len());
    for user in users {
        let username = user.username.trim().to_string();
        let password = user.password.clone();

        if username.is_empty() {
            return Err("WebUI username cannot be empty".to_string());
        }
        if password.is_empty() {
            return Err(format!("Password cannot be empty for user '{username}'"));
        }
        if password.len() < 8 {
            return Err(format!("Password for user '{username}' must be at least 8 characters"));
        }
        if !usernames.insert(username.to_lowercase()) {
            return Err(format!("Duplicate WebUI username '{username}'"));
        }
        normalized.push((username, password));
    }
    Ok(normalized)
}

fn create_setup_temp_path(file_path: &FsPath) -> PathBuf {
    let file_name =
        file_path.file_name().and_then(|value| value.to_str()).filter(|value| !value.is_empty()).unwrap_or("setup");
    let temp_name = format!(".{file_name}.tmp-{}-{}", std::process::id(), rand::rng().random::<u64>());
    match file_path.parent() {
        Some(parent) => parent.join(temp_name),
        None => PathBuf::from(temp_name),
    }
}

async fn replace_file_atomic(source: &FsPath, target: &FsPath) -> std::io::Result<()> {
    // Windows fallback note:
    // `rename(source, target)` may fail when `target` exists, so we try remove+rename there.
    // That sequence is not atomic and has a TOCTOU race window if another process/thread
    // touches `target` between the remove and rename calls. We currently accept this
    // limitation for setup mode writes; a stricter approach would use a platform-specific
    // atomic replacement API (for example Windows ReplaceFile) in a dedicated implementation.
    match tokio::fs::rename(source, target).await {
        Ok(()) => Ok(()),
        Err(err) => {
            #[cfg(windows)]
            {
                if target.exists() {
                    tokio::fs::remove_file(target).await?;
                    return tokio::fs::rename(source, target).await;
                }
            }
            Err(err)
        }
    }
}

async fn restore_file_snapshot(file_path: &FsPath, snapshot: Option<&[u8]>) -> Result<(), String> {
    match snapshot {
        Some(content) => tokio::fs::write(file_path, content).await.map_err(|err| err.to_string()),
        None => match tokio::fs::remove_file(file_path).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.to_string()),
        },
    }
}

async fn cleanup_temp_file(file_path: &FsPath) {
    if let Err(err) = tokio::fs::remove_file(file_path).await {
        if err.kind() != ErrorKind::NotFound {
            warn!("Setup mode: failed to remove temp file '{}': {err}", file_path.display());
        }
    }
}

enum SetupPersistAction<'a> {
    Config(&'a ConfigDto),
    Sources(&'a SourcesConfigDto),
    Templates(&'a TemplateDefinitionDto),
    ApiProxy(&'a ApiProxyConfigDto),
    UserFile(&'a str),
}

impl SetupPersistAction<'_> {
    async fn write(&self, temp_path: &FsPath) -> Result<(), SetupPersistWriteError> {
        match self {
            Self::Config(payload) => persist_yaml_file(temp_path, *payload).await,
            Self::Sources(payload) => persist_yaml_file(temp_path, *payload).await,
            Self::Templates(payload) => persist_yaml_file(temp_path, *payload).await,
            Self::ApiProxy(payload) => persist_yaml_file(temp_path, *payload).await,
            Self::UserFile(content) => tokio::fs::write(temp_path, content).await.map_err(SetupPersistWriteError::Io),
        }
    }
}

/// Opens the setup again when an attempt ends without success, also when the client leaves or the save panics.
struct SetupAttempt<'a> {
    completed: &'a AtomicBool,
    succeeded: bool,
}

impl Drop for SetupAttempt<'_> {
    fn drop(&mut self) {
        if !self.succeeded {
            self.completed.store(false, Ordering::Release);
        }
    }
}

async fn setup_complete(
    State(state): State<Arc<SetupModeState>>,
    axum::extract::Json(req): axum::extract::Json<SetupCompleteRequestDto>,
) -> impl IntoResponse + Send {
    if state.completed.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return (StatusCode::CONFLICT, axum::Json(json!({ "error": "Setup has already been completed" })))
            .into_response();
    }

    let mut attempt = SetupAttempt { completed: &state.completed, succeeded: false };
    let response = setup_complete_inner(state.clone(), req).await;
    if response.status().is_success() {
        attempt.succeeded = true;
        let mut shutdown_tx = state.shutdown_tx.lock().await;
        if let Some(tx) = shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
    response
}

#[allow(clippy::too_many_lines)]
async fn setup_complete_inner(
    state: Arc<SetupModeState>,
    mut req: SetupCompleteRequestDto,
) -> axum::response::Response {
    ensure_setup_defaults(&mut req.app_config.config, state.home_path.as_str());

    if let Err(err) = req.app_config.config.prepare(false) {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({ "error": err.to_string() }))).into_response();
    }
    if !req.app_config.config.is_valid() {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({ "error": "Invalid config.yml content" }))).into_response();
    }
    // The setup save uses the same enabled-block validation as the normal
    // config save, so an invalid block never reaches the written files.
    if let Some(subsonic) = req.app_config.config.subsonic.as_ref() {
        if let Err(err) = crate::model::SubsonicConfig::from(subsonic).prepare() {
            return (StatusCode::BAD_REQUEST, axum::Json(json!({ "error": err.to_string() }))).into_response();
        }
    }
    if let Some(web_player) = req.app_config.config.web_player.as_ref() {
        if let Err(err) = crate::model::WebPlayerConfig::from(web_player).prepare() {
            return (StatusCode::BAD_REQUEST, axum::Json(json!({ "error": err.to_string() }))).into_response();
        }
    }
    if let Err(err) = validate_library_paths_from_dto(&req.app_config.config) {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({ "error": err.to_string() }))).into_response();
    }

    let template_file_path = PathBuf::from(resolve_template_persist_file_path(
        req.app_config.config.template_path.as_deref(),
        state.output_dir.to_string_lossy().as_ref(),
    ));
    let prepared_templates =
        match prepare_setup_validation_templates(&req.app_config, template_file_path.to_string_lossy().as_ref()) {
            Ok(templates) => templates,
            Err(err) => {
                return (StatusCode::BAD_REQUEST, axum::Json(json!({ "error": err.to_string() }))).into_response();
            }
        };

    if let Err(err) = req.app_config.sources.prepare(
        false,
        req.app_config.config.get_hdhr_device_overview().as_ref(),
        prepared_templates.as_deref(),
    ) {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({ "error": err.to_string() }))).into_response();
    }

    // The server would refuse to start with a filter that does not compile.
    if let Err(err) = crate::model::Config::from(&req.app_config.config).compile_filters(prepared_templates.as_deref())
    {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({ "error": err.to_string() }))).into_response();
    }

    let mut api_proxy = req.app_config.api_proxy.clone().unwrap_or_default();
    if api_proxy.server.is_empty() {
        api_proxy.server.push(create_default_api_proxy_server());
    }
    if let Err(err) = api_proxy.prepare_with_templates(prepared_templates.as_deref()) {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({ "error": err.to_string() }))).into_response();
    }

    let users = match validate_web_users(&req.web_users) {
        Ok(users) => users,
        Err(err) => return (StatusCode::BAD_REQUEST, axum::Json(json!({ "error": err }))).into_response(),
    };

    let template_definition_to_persist = setup_templates_to_persist(&req.app_config);
    let mut persist_paths =
        vec![&state.config_file_path, &state.source_file_path, &state.api_proxy_file_path, &state.user_file_path];
    if template_definition_to_persist.is_some() {
        persist_paths.push(&template_file_path);
    }
    for file_path in persist_paths {
        if let Err(err) = ensure_parent_dir(file_path).await {
            return setup_io_error_response(file_path, "create parent directory", &err);
        }
    }

    req.app_config.sources = sanitize_sources_for_persist(req.app_config.sources.clone()).await;

    let mut user_lines: Vec<String> = Vec::with_capacity(users.len());
    for (username, password) in users {
        let password_for_hash = password;
        let hash_result = tokio::task::spawn_blocking(move || generate_password_from_input(&password_for_hash)).await;
        match hash_result {
            Ok(Ok(hash)) => user_lines.push(format!("{username}:{hash}")),
            Ok(Err(err)) => {
                let err_message = err.to_string();
                let status_code = if err_message == "Password too short min length 8" {
                    StatusCode::BAD_REQUEST
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                };
                return (
                    status_code,
                    axum::Json(
                        json!({ "error": format!("Failed to hash password for user '{username}': {err_message}") }),
                    ),
                )
                    .into_response();
            }
            Err(err) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(json!({ "error": format!("Failed to hash password for user '{username}': {err}") })),
                )
                    .into_response();
            }
        }
    }

    let user_file_content = format!("{}\n", user_lines.join("\n"));
    let mut pending_writes: Vec<(PathBuf, PathBuf, SetupPersistAction<'_>)> = vec![
        (
            state.config_file_path.clone(),
            create_setup_temp_path(&state.config_file_path),
            SetupPersistAction::Config(&req.app_config.config),
        ),
        (
            state.source_file_path.clone(),
            create_setup_temp_path(&state.source_file_path),
            SetupPersistAction::Sources(&req.app_config.sources),
        ),
        (
            state.api_proxy_file_path.clone(),
            create_setup_temp_path(&state.api_proxy_file_path),
            SetupPersistAction::ApiProxy(&api_proxy),
        ),
        (
            state.user_file_path.clone(),
            create_setup_temp_path(&state.user_file_path),
            SetupPersistAction::UserFile(&user_file_content),
        ),
    ];
    if let Some(template_definition) = template_definition_to_persist.as_ref() {
        pending_writes.push((
            template_file_path.clone(),
            create_setup_temp_path(&template_file_path),
            SetupPersistAction::Templates(template_definition),
        ));
    }

    for (index, (target_path, temp_path, action)) in pending_writes.iter().enumerate() {
        if let Err(err) = action.write(temp_path).await {
            for (_, cleanup_path, _) in pending_writes.iter().take(index + 1) {
                cleanup_temp_file(cleanup_path).await;
            }
            return match err {
                SetupPersistWriteError::Io(io_err) => setup_io_error_response(target_path, "write file", &io_err),
                SetupPersistWriteError::Serialize(serialize_err) => {
                    error!(
                        "Setup mode: failed to serialize setup content for '{}': {serialize_err}",
                        target_path.display()
                    );
                    (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({ "error": "Internal server error" })))
                        .into_response()
                }
            };
        }
    }

    let file_pairs: Vec<(PathBuf, PathBuf)> =
        pending_writes.into_iter().map(|(target_path, temp_path, _)| (target_path, temp_path)).collect();

    let mut snapshots: Vec<Option<Vec<u8>>> = Vec::with_capacity(file_pairs.len());
    for (target, _) in &file_pairs {
        let snapshot = match tokio::fs::read(target).await {
            Ok(content) => Some(content),
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => {
                for (_, temp_path) in &file_pairs {
                    cleanup_temp_file(temp_path).await;
                }
                return setup_io_error_response(target, "read current file", &err);
            }
        };
        snapshots.push(snapshot);
    }

    let mut committed_indices: Vec<usize> = Vec::with_capacity(file_pairs.len());
    for (index, (target, temp_path)) in file_pairs.iter().enumerate() {
        if let Err(err) = replace_file_atomic(temp_path, target).await {
            for committed_index in committed_indices.iter().rev() {
                let (committed_target, _) = &file_pairs[*committed_index];
                if let Err(restore_err) =
                    restore_file_snapshot(committed_target, snapshots[*committed_index].as_deref()).await
                {
                    error!(
                        "Setup mode: failed to rollback '{}' after write failure: {restore_err}",
                        committed_target.display()
                    );
                }
            }
            for (_, pending_temp) in file_pairs.iter().skip(index) {
                cleanup_temp_file(pending_temp).await;
            }
            return setup_io_error_response(target, "replace file", &err);
        }
        committed_indices.push(index);
    }

    req.app_config.api_proxy = Some(api_proxy);
    {
        let mut draft = state.draft.write().await;
        *draft = req.app_config;
    }

    axum::Json(json!({
        "message": "Setup completed successfully. The server is starting."
    }))
    .into_response()
}

fn create_compression_layer() -> tower_http::compression::CompressionLayer<impl Predicate> {
    // Body-aware 1 KiB cutoff is delegated to `SizeAbove` so the two layers
    // share the same size-detection logic (Content-Length first, then
    // Body::size_hint::exact, defaulting to compress when size is unknown).
    let predicate = DefaultPredicate::new().and(SizeAbove::new(1024)).and(
        |_status: axum::http::StatusCode,
         _version: axum::http::Version,
         headers: &axum::http::HeaderMap,
         _extensions: &axum::http::Extensions| {
            if let Some(content_type) = headers.get(axum::http::header::CONTENT_TYPE) {
                if let Ok(ct) = content_type.to_str() {
                    // Disable compression for wasm , WebKit browser dont like it.
                    // Also skip compression for binary, already-compressed, or non-compressible types.
                    if ct.starts_with("application/wasm")
                        || ct.starts_with("video/")
                        || ct.starts_with("audio/")
                        || ct.starts_with("image/")
                        || ct.starts_with("application/octet-stream")
                    {
                        return false;
                    }
                }
            }
            true
        },
    );
    tower_http::compression::CompressionLayer::new()
        .br(false)
        .deflate(true)
        .gzip(true)
        .zstd(false)
        .compress_when(predicate)
}

pub(super) fn setup_router(state: Arc<SetupModeState>) -> Router {
    let web_dir = state.web_dir.clone();
    Router::new()
        .route("/healthcheck", axum::routing::get(setup_healthcheck))
        .nest(
            "/auth",
            Router::new()
                .route("/token", axum::routing::post(setup_token))
                .route("/refresh", axum::routing::post(setup_token_refresh)),
        )
        .nest(
            "/api/v1",
            Router::new()
                .route("/config", axum::routing::get(setup_get_config))
                .route("/config/apiproxy", axum::routing::get(setup_get_api_proxy))
                .route("/setup/complete", axum::routing::post(setup_complete))
                .route("/setup/test-source", axum::routing::post(super::setup_source_test::test_source)),
        )
        .route("/api/{*path}", axum::routing::get(api_not_found))
        .route("/ws", axum::routing::get(api_not_found))
        .route("/config.json", axum::routing::get(setup_config_json))
        .route("/", axum::routing::get(setup_index))
        .route("/{filename}", axum::routing::get(setup_root_file))
        .nest_service("/assets", ServeDir::new(web_dir.join("assets")))
        .nest_service("/static", ServeDir::new(web_dir.join("static")))
        // The scripts the web UI module imports; without them the page stays empty.
        .nest_service("/snippets", ServeDir::new(web_dir.join("snippets")))
        .fallback(axum::routing::get(setup_index))
        .layer(create_cors_layer([
            axum::http::Method::GET,
            axum::http::Method::POST,
            axum::http::Method::PUT,
            axum::http::Method::OPTIONS,
            axum::http::Method::HEAD,
        ]))
        .layer(create_compression_layer())
        .with_state(state)
}

const SETUP_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn start_setup_server(paths: &ConfigPaths, missing_files: &[String]) -> Result<(), TuliproxError> {
    start_setup_server_with_shutdown_timeout(paths, missing_files, SETUP_SHUTDOWN_TIMEOUT).await
}

async fn start_setup_server_with_shutdown_timeout(
    paths: &ConfigPaths,
    missing_files: &[String],
    shutdown_timeout: Duration,
) -> Result<(), TuliproxError> {
    let draft = build_initial_draft(paths).await;
    let (host, port, web_root) = setup_bind_values(&draft, paths.home_path.as_str());
    let web_dir = resolve_setup_web_dir(&web_root, paths.home_path.as_str()).ok_or_else(|| {
        TuliproxError::Server(format!("Setup mode requires a web directory. Tried '{}'", web_root.display()))
    })?;

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let state = Arc::new(SetupModeState {
        draft: Arc::new(RwLock::new(draft)),
        home_path: paths.home_path.clone(),
        output_dir: PathBuf::from(&paths.config_path),
        config_file_path: PathBuf::from(&paths.config_file_path),
        source_file_path: PathBuf::from(&paths.sources_file_path),
        api_proxy_file_path: PathBuf::from(&paths.api_proxy_file_path),
        user_file_path: PathBuf::from(&paths.config_path).join(USER_FILE),
        web_dir,
        missing_files: Arc::new(missing_files.to_vec()),
        completed: AtomicBool::new(false),
        shutdown_tx: Mutex::new(Some(shutdown_tx)),
        source_test_lock: Arc::new(Mutex::new(())),
    });

    info!("Setup mode enabled.");
    info!("Setup output directory: {}", state.output_dir.display());
    info!("Setup web root: {}", state.web_dir.display());
    info!("Setup server running: http://{host}:{port}");

    let router = setup_router(state);

    let listener = tokio::net::TcpListener::bind(format!("{host}:{port}"))
        .await
        .map_err(|err| TuliproxError::Server(format!("Failed to bind setup server to {host}:{port}: {err}")))?;

    run_setup_server(listener, router, shutdown_rx, shutdown_timeout).await
}

pub(super) async fn run_setup_server(
    listener: tokio::net::TcpListener,
    router: Router,
    shutdown_rx: oneshot::Receiver<()>,
    shutdown_timeout: Duration,
) -> Result<(), TuliproxError> {
    let (closing_tx, closing_rx) = oneshot::channel::<()>();
    let serve = axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
            let _ = closing_tx.send(());
        });
    // The limit counts from the end of the setup: an idle keep-alive connection must not hold the port.
    // Dropping the serve future drops the listener.
    let overdue = async {
        let _ = closing_rx.await;
        tokio::time::sleep(shutdown_timeout).await;
    };
    tokio::select! {
        result = async { serve.await } => {
            result.map_err(|err| TuliproxError::Server(format!("Setup server error: {err}")))
        }
        () = overdue => {
            warn!("Setup mode: open connections did not end within {shutdown_timeout:?}, closing the setup server");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::setup_complete_inner;
    use super::{
        api_proxy_or_default, setup_complete, setup_router, SetupCompleteRequestDto, SetupModeState,
        SetupWebUserCredentialDto,
    };
    use axum::{
        body::{to_bytes, Body},
        extract::State,
        http::{Request, StatusCode},
    };
    use shared::model::{ApiProxyConfigDto, AppConfigDto, TargetUserDto};
    use std::{
        path::PathBuf,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
    };
    #[cfg(unix)]
    use tokio::sync::oneshot;
    use tokio::sync::{Mutex, RwLock};
    use tower::ServiceExt;

    #[test]
    fn setup_api_proxy_or_default_preserves_existing_credentials() {
        let app_config = AppConfigDto {
            api_proxy: Some(ApiProxyConfigDto {
                user: vec![TargetUserDto {
                    target: "target-a".to_string(),
                    credentials: vec![shared::model::ProxyUserCredentialsDto {
                        username: "alice".to_string(),
                        password: "alice-password".to_string(),
                        token: Some("alice-token".to_string()),
                        ..Default::default()
                    }],
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let api_proxy = api_proxy_or_default(&app_config);
        let creds = &api_proxy.user[0].credentials[0];
        assert_eq!(creds.password, "alice-password");
        assert_eq!(creds.token.as_deref(), Some("alice-token"));
    }

    #[tokio::test]
    async fn setup_server_delivers_every_file_of_the_web_ui() -> Result<(), Box<dyn std::error::Error>> {
        let web = tempfile::tempdir()?;
        let files = ["app.js", "assets/fonts.css", "static/docs.txt", "snippets/frontend-1/src/media.js"];
        std::fs::write(web.path().join("index.html"), "start page")?;
        for file in files {
            let path = web.path().join(file);
            std::fs::create_dir_all(path.parent().ok_or("no parent")?)?;
            std::fs::write(path, file)?;
        }
        let state = Arc::new(SetupModeState {
            draft: Arc::new(RwLock::new(AppConfigDto::default())),
            home_path: String::new(),
            output_dir: PathBuf::new(),
            config_file_path: PathBuf::new(),
            source_file_path: PathBuf::new(),
            api_proxy_file_path: PathBuf::new(),
            user_file_path: PathBuf::new(),
            web_dir: web.path().to_path_buf(),
            missing_files: Arc::new(Vec::new()),
            completed: AtomicBool::new(false),
            shutdown_tx: Mutex::new(None),
            source_test_lock: Arc::new(Mutex::new(())),
        });
        let router = setup_router(state);
        for file in files {
            let response = router.clone().oneshot(Request::get(format!("/{file}")).body(Body::empty())?).await?;
            assert_eq!(response.status(), StatusCode::OK, "{file}");
            assert_eq!(to_bytes(response.into_body(), 1024).await?, file.as_bytes(), "{file}");
        }
        Ok(())
    }

    #[test]
    fn setup_api_proxy_or_default_creates_server_when_missing() {
        let api_proxy = api_proxy_or_default(&AppConfigDto::default());
        assert_eq!(api_proxy.server.len(), 1);
        assert_ne!(api_proxy.server[0].host.trim(), "");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn setup_complete_reports_permission_denied_for_unwritable_target_dir(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        struct PermissionResetGuard(PathBuf);
        impl Drop for PermissionResetGuard {
            fn drop(&mut self) {
                if let Ok(metadata) = std::fs::metadata(&self.0) {
                    let mut permissions = metadata.permissions();
                    permissions.set_mode(0o755);
                    let _ = std::fs::set_permissions(&self.0, permissions);
                }
            }
        }
        // Safety: `geteuid` is a pure libc query with no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return Ok(());
        }

        let temp_dir = tempfile::tempdir()?;
        let readonly_dir = temp_dir.path().join("readonly");
        tokio::fs::create_dir_all(&readonly_dir).await?;

        let mut readonly_permissions = tokio::fs::metadata(&readonly_dir).await?.permissions();
        readonly_permissions.set_mode(0o555);
        tokio::fs::set_permissions(&readonly_dir, readonly_permissions).await?;
        let _permission_reset_guard = PermissionResetGuard(readonly_dir.clone());

        let (shutdown_tx, _shutdown_rx) = oneshot::channel::<()>();
        let state = Arc::new(SetupModeState {
            draft: Arc::new(RwLock::new(AppConfigDto::default())),
            home_path: temp_dir.path().to_string_lossy().to_string(),
            output_dir: readonly_dir.clone(),
            config_file_path: readonly_dir.join("config.yml"),
            source_file_path: readonly_dir.join("source.yml"),
            api_proxy_file_path: readonly_dir.join("api-proxy.yml"),
            user_file_path: readonly_dir.join("user.txt"),
            web_dir: PathBuf::from(temp_dir.path()),
            missing_files: Arc::new(vec![]),
            completed: AtomicBool::new(false),
            shutdown_tx: Mutex::new(Some(shutdown_tx)),
            source_test_lock: Arc::new(Mutex::new(())),
        });

        let req = SetupCompleteRequestDto {
            app_config: AppConfigDto::default(),
            web_users: vec![SetupWebUserCredentialDto {
                username: "admin".to_string(),
                password: "password123".to_string(),
            }],
        };
        let response = setup_complete_inner(state, req).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let body = to_bytes(response.into_body(), usize::MAX).await?;
        let payload: serde_json::Value = serde_json::from_slice(&body)?;
        let error_message = payload
            .get("error")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| std::io::Error::other("setup response is missing error field"))?;

        assert_eq!(error_message, "Permission denied while accessing requested resource");

        Ok(())
    }

    #[tokio::test]
    async fn setup_can_be_repeated_after_the_client_left() -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let state = Arc::new(SetupModeState {
            draft: Arc::new(RwLock::new(AppConfigDto::default())),
            home_path: temp_dir.path().to_string_lossy().to_string(),
            output_dir: temp_dir.path().to_path_buf(),
            config_file_path: temp_dir.path().join("config.yml"),
            source_file_path: temp_dir.path().join("source.yml"),
            api_proxy_file_path: temp_dir.path().join("api-proxy.yml"),
            user_file_path: temp_dir.path().join("user.txt"),
            web_dir: temp_dir.path().to_path_buf(),
            missing_files: Arc::new(vec![]),
            completed: AtomicBool::new(false),
            shutdown_tx: Mutex::new(None),
            source_test_lock: Arc::new(Mutex::new(())),
        });
        let req = SetupCompleteRequestDto {
            app_config: AppConfigDto::default(),
            web_users: vec![SetupWebUserCredentialDto {
                username: "admin".to_string(),
                password: "password123".to_string(),
            }],
        };
        let mut request = Box::pin(setup_complete(State(Arc::clone(&state)), axum::extract::Json(req)));
        assert!(futures::poll!(request.as_mut()).is_pending(), "the save waits for the disk");
        assert!(state.completed.load(Ordering::Acquire), "a running save keeps others out");
        drop(request);
        assert!(!state.completed.load(Ordering::Acquire), "a save that was given up must not block the next one");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn setup_complete_rejects_a_filter_that_does_not_compile() -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let (shutdown_tx, _shutdown_rx) = oneshot::channel::<()>();
        let config_file_path = temp_dir.path().join("config.yml");
        let state = Arc::new(SetupModeState {
            draft: Arc::new(RwLock::new(AppConfigDto::default())),
            home_path: temp_dir.path().to_string_lossy().to_string(),
            output_dir: temp_dir.path().to_path_buf(),
            config_file_path: config_file_path.clone(),
            source_file_path: temp_dir.path().join("source.yml"),
            api_proxy_file_path: temp_dir.path().join("api-proxy.yml"),
            user_file_path: temp_dir.path().join("user.txt"),
            web_dir: PathBuf::from(temp_dir.path()),
            missing_files: Arc::new(vec![]),
            completed: AtomicBool::new(false),
            shutdown_tx: Mutex::new(Some(shutdown_tx)),
            source_test_lock: Arc::new(Mutex::new(())),
        });

        let mut app_config = AppConfigDto::default();
        app_config.config.web_player = Some(shared::model::WebPlayerConfigDto {
            progress_filter: Some("Group = \"!MISSING!\"".to_string()),
            ..Default::default()
        });
        let req = SetupCompleteRequestDto {
            app_config,
            web_users: vec![SetupWebUserCredentialDto {
                username: "admin".to_string(),
                password: "password123".to_string(),
            }],
        };
        let response = setup_complete_inner(state, req).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), usize::MAX).await?;
        let payload: serde_json::Value = serde_json::from_slice(&body)?;
        let error_message = payload
            .get("error")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| std::io::Error::other("setup response is missing error field"))?;
        assert!(error_message.contains("progress_filter"), "{error_message}");
        assert!(!config_file_path.exists(), "the invalid config must not be written");

        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn setup_complete_rejects_enabled_subsonic_with_zero_transcode_cap() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp_dir = tempfile::tempdir()?;
        let (shutdown_tx, _shutdown_rx) = oneshot::channel::<()>();
        let config_file_path = temp_dir.path().join("config.yml");
        let state = Arc::new(SetupModeState {
            draft: Arc::new(RwLock::new(AppConfigDto::default())),
            home_path: temp_dir.path().to_string_lossy().to_string(),
            output_dir: temp_dir.path().to_path_buf(),
            config_file_path: config_file_path.clone(),
            source_file_path: temp_dir.path().join("source.yml"),
            api_proxy_file_path: temp_dir.path().join("api-proxy.yml"),
            user_file_path: temp_dir.path().join("user.txt"),
            web_dir: PathBuf::from(temp_dir.path()),
            missing_files: Arc::new(vec![]),
            completed: AtomicBool::new(false),
            shutdown_tx: Mutex::new(Some(shutdown_tx)),
            source_test_lock: Arc::new(Mutex::new(())),
        });

        let mut app_config = AppConfigDto::default();
        app_config.config.subsonic =
            Some(shared::model::SubsonicConfigDto { enabled: true, max_transcodes: 0, ..Default::default() });
        let req = SetupCompleteRequestDto {
            app_config,
            web_users: vec![SetupWebUserCredentialDto {
                username: "admin".to_string(),
                password: "password123".to_string(),
            }],
        };
        let response = setup_complete_inner(state, req).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "an enabled block with a zero cap must answer 400");
        let body = to_bytes(response.into_body(), usize::MAX).await?;
        let payload: serde_json::Value = serde_json::from_slice(&body)?;
        let error_message = payload
            .get("error")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| std::io::Error::other("setup response is missing error field"))?;
        assert!(error_message.contains("max_transcodes"), "{error_message}");
        assert!(!config_file_path.exists(), "the invalid config must not be written");

        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn setup_complete_accepts_disabled_subsonic_with_zero_transcode_cap() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp_dir = tempfile::tempdir()?;
        let (shutdown_tx, _shutdown_rx) = oneshot::channel::<()>();
        let config_file_path = temp_dir.path().join("config.yml");
        let state = Arc::new(SetupModeState {
            draft: Arc::new(RwLock::new(AppConfigDto::default())),
            home_path: temp_dir.path().to_string_lossy().to_string(),
            output_dir: temp_dir.path().to_path_buf(),
            config_file_path: config_file_path.clone(),
            source_file_path: temp_dir.path().join("source.yml"),
            api_proxy_file_path: temp_dir.path().join("api-proxy.yml"),
            user_file_path: temp_dir.path().join("user.txt"),
            web_dir: PathBuf::from(temp_dir.path()),
            missing_files: Arc::new(vec![]),
            completed: AtomicBool::new(false),
            shutdown_tx: Mutex::new(Some(shutdown_tx)),
            source_test_lock: Arc::new(Mutex::new(())),
        });

        let mut app_config = AppConfigDto::default();
        app_config.config.subsonic =
            Some(shared::model::SubsonicConfigDto { enabled: false, max_transcodes: 0, ..Default::default() });
        let req = SetupCompleteRequestDto {
            app_config,
            web_users: vec![SetupWebUserCredentialDto {
                username: "admin".to_string(),
                password: "password123".to_string(),
            }],
        };
        let response = setup_complete_inner(state, req).await;
        assert_eq!(response.status(), StatusCode::OK, "a disabled block skips the transcode cap check");
        assert!(config_file_path.exists(), "the valid setup must be written");

        Ok(())
    }
}
