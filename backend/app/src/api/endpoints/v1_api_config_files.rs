use crate::{
    api::{
        api_utils::internal_server_error,
        auth_middleware::permission_layer,
        config_file::{ConfigFile, CONFIG_SOURCES_SAVE_LOCK},
        endpoints::v1_api_config::file_revision_from_bytes as hash_of,
        model::{AppState, EventMessage},
    },
    model::TargetUser,
    repository::{get_api_user_db_path, load_api_user},
};
use axum::{
    extract::{DefaultBodyLimit, Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use log::error;
use shared::{
    model::{
        permission::Permission, ConfigFileCheckDto, ConfigFileCheckResultDto, ConfigFileErrorDto, ConfigFileSaveDto,
        ConfigFileSavedDto, ConfigType, HdHomeRunDeviceOverview, SourcesConfigDto,
    },
    utils::CONSTANTS,
};
use std::{
    path::{Component, PathBuf},
    sync::Arc,
};

/// Largest accepted config file text, in bytes.
pub(crate) const MAX_CONFIG_FILE_TEXT_BYTES: usize = 1024 * 1024;
/// Largest accepted request body, in bytes. The JSON body carries the text
/// escaped, so it may exceed the text limit itself.
pub(crate) const MAX_CONFIG_FILE_BODY_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigFileKind {
    Mapping,
    Template,
}

impl ConfigFileKind {
    fn label(self) -> &'static str {
        match self {
            Self::Mapping => "mapping",
            Self::Template => "template",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Mapping => "Mapping",
            Self::Template => "Template",
        }
    }

    fn path(self, ctx: &ConfigFilesContext) -> &str {
        match self {
            Self::Mapping => ctx.mapping_path.as_str(),
            Self::Template => ctx.template_path.as_str(),
        }
    }

    fn route_prefix(self) -> &'static str {
        match self {
            Self::Mapping => "/config/mapping-files",
            Self::Template => "/config/template-files",
        }
    }
}

/// Resolved mapping and template locations plus the backup directory,
/// copied out of the live snapshots before any lock is taken.
#[derive(Debug, Clone)]
pub(crate) struct ConfigFilesContext {
    pub(crate) template_path: String,
    mapping_path: String,
    backup_dir: String,
    pub(crate) sources_path: String,
    api_proxy_path: String,
}

pub(crate) fn config_files_context(app_state: &AppState) -> ConfigFilesContext {
    let paths = app_state.app_config.paths.load();
    let config = app_state.app_config.config.load();
    let (template_path, mapping_path) = crate::config_loader::resolve_template_and_mapping_paths(
        &paths,
        config.template_path.as_deref(),
        config.mapping_path.as_deref(),
    );
    ConfigFilesContext {
        template_path,
        mapping_path,
        backup_dir: config.get_backup_dir().into_owned(),
        sources_path: paths.sources_file_path.clone(),
        api_proxy_path: paths.api_proxy_file_path.clone(),
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ConfigFileEntry {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
}

pub(crate) struct ValidationError {
    pub(crate) message: String,
    pub(crate) file: Option<String>,
    pub(crate) line: Option<usize>,
    pub(crate) column: Option<usize>,
    pub(crate) in_script: bool,
}

pub(crate) fn validation_error(message: String, file: Option<String>) -> ValidationError {
    ValidationError { message, file, line: None, column: None, in_script: false }
}

pub(crate) fn error_response(status: StatusCode, body: ConfigFileErrorDto) -> Response {
    (status, Json(body)).into_response()
}

pub(crate) fn plain_error(status: StatusCode, error: String) -> Response {
    error_response(
        status,
        ConfigFileErrorDto { error, file: None, line: None, column: None, in_script: false, hash: None },
    )
}

pub(crate) fn file_error(status: StatusCode, error: String, file: &str) -> Response {
    error_response(
        status,
        ConfigFileErrorDto {
            error,
            file: Some(file.to_string()),
            line: None,
            column: None,
            in_script: false,
            hash: None,
        },
    )
}

fn conflict_response(kind: ConfigFileKind, name: &str, current_hash: &str) -> Response {
    error_response(
        StatusCode::CONFLICT,
        ConfigFileErrorDto {
            error: format!("{} file '{name}' changed on server; reload and retry", kind.label()),
            file: Some(name.to_string()),
            line: None,
            column: None,
            in_script: false,
            hash: Some(current_hash.to_string()),
        },
    )
}

/// A client supplied name is only usable when it cannot leave the config
/// directory by construction: no absolute prefix, no parent or current
/// directory segment and no backslash separator.
fn is_well_formed_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('\\')
        && std::path::Path::new(name).components().all(|component| matches!(component, Component::Normal(_)))
}

/// The directory a file must stay inside: the configured directory,
/// or the parent of the configured file for a single file configuration.
fn containment_root(path: &str) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_dir() {
        path
    } else {
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), std::path::Path::to_path_buf)
    }
}

/// True when `entry` resolves (symlinks followed) inside `root`.
fn resolves_inside(entry: &std::path::Path, root: &std::path::Path) -> bool {
    match (std::fs::canonicalize(entry), std::fs::canonicalize(root)) {
        (Ok(file), Ok(root)) => file.starts_with(&root),
        _ => false,
    }
}

async fn list_entries(kind: ConfigFileKind, path: &str) -> Result<Vec<ConfigFileEntry>, Box<Response>> {
    let path = path.to_string();
    match tokio::task::spawn_blocking(move || tuliprox_core::utils::list_mapping_files(&path)).await {
        Ok(Ok(files)) => Ok(files.into_iter().map(|(name, path)| ConfigFileEntry { name, path }).collect()),
        Ok(Err(err)) => {
            error!("Failed to list {} files: {err}", kind.label());
            Err(Box::new(internal_server_error!()))
        }
        Err(err) => {
            error!("Failed to list {} files: {err}", kind.label());
            Err(Box::new(internal_server_error!()))
        }
    }
}

/// Replaces every resolved `${env:VAR}` value occurring in `message` with
/// its reference, so a validation error built from env-resolved text can
/// never carry a secret into an answer or a log line. A value is also
/// matched in the forms a YAML parser prints it: double-quoted escapes,
/// single-quote doubling, both combined, and a plain multiline scalar
/// folded onto one line.
pub(crate) fn redact_env_values(message: &str, texts: &[String]) -> String {
    redact_env_values_and(message, texts, &[])
}

/// Like [`redact_env_values`], and removes the `secrets` as well. Both go into one list, longest first:
/// a secret that is the start of an env value must not leave the rest of that value behind.
pub(crate) fn redact_env_values_and(message: &str, texts: &[String], secrets: &[String]) -> String {
    let mut replacements: Vec<(String, String)> = Vec::new();
    for text in texts {
        for captures in CONSTANTS.re_env_var.captures_iter(text) {
            let Some(var) = captures.name("var").map(|value| value.as_str().to_string()) else {
                continue;
            };
            if let Ok(value) = std::env::var(&var) {
                if value.is_empty() {
                    continue;
                }
                let placeholder = format!("${{env:{var}}}");
                let escaped = value
                    .replace('\\', "\\\\")
                    .replace('\r', "\\r")
                    .replace('\n', "\\n")
                    .replace('\t', "\\t")
                    .replace('"', "\\\"");
                let doubled = escaped.replace('\'', "''");
                let folded = value.split('\n').map(str::trim).collect::<Vec<_>>().join(" ");
                // A snippet of the parser numbers its lines, so a multiline value is also matched line by line.
                let lines = value.lines().map(str::trim).filter(|line| value.contains('\n') && line.len() > 3);
                let whole = [value.clone(), escaped, doubled, value.replace('\'', "''"), folded];
                for variant in whole.into_iter().chain(lines.map(str::to_string)) {
                    if !variant.is_empty() && !replacements.iter().any(|(known, _)| known == &variant) {
                        replacements.push((variant, placeholder.clone()));
                    }
                }
            }
        }
    }
    for secret in secrets {
        if !secret.is_empty() && !replacements.iter().any(|(known, _)| known == secret) {
            replacements.push((secret.clone(), String::new()));
        }
    }
    replacements.sort_by_key(|item| std::cmp::Reverse(item.0.len()));
    // Text that was put in is never searched again, so a short value cannot break a placeholder.
    let mut parts: Vec<(std::borrow::Cow<'_, str>, bool)> = vec![(message.into(), false)];
    for (value, placeholder) in &replacements {
        parts = parts
            .into_iter()
            .flat_map(|(part, is_done)| {
                if is_done || !part.contains(value.as_str()) {
                    return vec![(part, is_done)];
                }
                let mut pieces = Vec::new();
                for (index, piece) in part.split(value.as_str()).enumerate() {
                    if index > 0 {
                        pieces.push((placeholder.as_str().into(), true));
                    }
                    pieces.push((piece.to_string().into(), false));
                }
                pieces
            })
            .collect();
    }
    parts.into_iter().map(|(part, _)| part).collect()
}

/// The 1-based line and column of a YAML error in `text`, when the parser
/// reports one. The position is read from the text as written, because a
/// position in the env-resolved text shifts columns behind a reference. A
/// text that only fails once resolved has no position in the written text.
pub(crate) fn yaml_error_position<T>(text: &str) -> (Option<usize>, Option<usize>)
where
    T: serde::de::DeserializeOwned,
{
    // A reference may stand for a number or a flag, so only the syntax of such a text can be checked.
    let checked = if CONSTANTS.re_env_var.is_match(text) {
        shared::utils::yaml_from_str::<serde_json::Value>(text).map(|_| ())
    } else {
        shared::utils::yaml_from_str::<T>(text).map(|_| ())
    };
    match checked {
        Ok(()) => (None, None),
        Err(err) => err.location().map_or((None, None), |location| {
            (usize::try_from(location.line()).ok(), usize::try_from(location.column()).ok())
        }),
    }
}

/// The sources DTO of the file on disk, env-resolved and unprepared, for
/// its inline templates and its target mapping references. The normal load
/// needs a readable sources file, so the validation does too.
pub(crate) fn read_sources_dto(sources_path: &str) -> Result<Option<SourcesConfigDto>, ValidationError> {
    if sources_path.is_empty() {
        return Ok(None);
    }
    let unreadable = || validation_error("source.yml can't be read, correct it first".to_string(), None);
    let text = std::fs::read_to_string(sources_path).map_err(|_| unreadable())?;
    let resolved = tuliprox_core::utils::resolve_env_var(&text);
    shared::utils::yaml_from_str::<SourcesConfigDto>(&resolved)
        .map(Some)
        // The parser quotes the text around an error, which can hold provider credentials.
        .map_err(|_| unreadable())
}

/// The texts of the files at `path`, in merge order, skipping unreadable ones.
pub(crate) fn file_texts_at(path: &str) -> Vec<String> {
    tuliprox_core::utils::list_mapping_files(path)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, entry_path)| std::fs::read_to_string(entry_path).ok())
        .collect()
}

/// Texts of the source file and the template files, whose resolved values can show up in an error.
pub(crate) fn related_texts(sources_path: &str, template_path: &str) -> Vec<String> {
    let mut texts = std::fs::read_to_string(sources_path).ok().into_iter().collect::<Vec<_>>();
    texts.extend(file_texts_at(template_path));
    texts
}

/// The candidate whose path appears last in `message`, for errors that name a file by its path.
pub(crate) fn file_for_path_in_message(message: &str, candidates: &[(String, PathBuf)]) -> Option<String> {
    candidates
        .iter()
        .filter_map(|(name, path)| message.rfind(&path.display().to_string()).map(|pos| (pos, name.clone())))
        .max_by_key(|(pos, _)| *pos)
        .map(|(_, name)| name)
}

pub(crate) async fn resolve_entry(
    kind: ConfigFileKind,
    ctx: &ConfigFilesContext,
    name: &str,
) -> Result<(ConfigFileEntry, Vec<ConfigFileEntry>), Box<Response>> {
    if !is_well_formed_name(name) {
        return Err(Box::new(file_error(
            StatusCode::BAD_REQUEST,
            format!("invalid {} file name '{name}'", kind.label()),
            name,
        )));
    }
    let entries = list_entries(kind, kind.path(ctx)).await?;
    let Some(mut entry) = entries.iter().find(|candidate| candidate.name == name).cloned() else {
        return Err(Box::new(file_error(
            StatusCode::NOT_FOUND,
            format!("unknown {} file '{name}'", kind.label()),
            name,
        )));
    };
    let root = containment_root(kind.path(ctx));
    if !resolves_inside(&entry.path, &root) {
        return Err(Box::new(file_error(
            StatusCode::BAD_REQUEST,
            format!("{} file '{name}' resolves outside the {} directory", kind.label(), kind.label()),
            name,
        )));
    }
    // Write through a link inside the directory instead of replacing it with a file.
    if let Ok(resolved) = std::fs::canonicalize(&entry.path) {
        entry.path = resolved;
    }
    Ok((entry, entries))
}

pub(crate) struct ReadTexts {
    /// Name, path and text of every file, with the new text in place of the
    /// replaced file. Other files are served exactly as read from disk.
    pub(crate) files: Vec<(String, PathBuf, String)>,
    /// The replaced file as it is on disk, for the hash check and rollback.
    pub(crate) target_bytes: Vec<u8>,
}

/// Reads every file with `new_text` in place of `replaced`. A second
/// name that links to the replaced file gets the new text too.
pub(crate) async fn read_texts(
    kind: ConfigFileKind,
    entries: &[ConfigFileEntry],
    replaced: &ConfigFileEntry,
    new_text: &str,
) -> Result<ReadTexts, Box<Response>> {
    let mut files = Vec::with_capacity(entries.len());
    let mut target_bytes = Vec::new();
    for entry in entries {
        let bytes = match tokio::fs::read(&entry.path).await {
            Ok(bytes) => bytes,
            Err(err) => {
                error!("Failed to read {} file '{}': {err}", kind.label(), entry.name);
                return Err(Box::new(internal_server_error!()));
            }
        };
        let same_file = std::fs::canonicalize(&entry.path).is_ok_and(|path| path == replaced.path);
        if entry.name == replaced.name || same_file {
            target_bytes = bytes;
            files.push((entry.name.clone(), entry.path.clone(), new_text.to_string()));
        } else {
            match String::from_utf8(bytes) {
                Ok(text) => files.push((entry.name.clone(), entry.path.clone(), text)),
                Err(_) => {
                    return Err(Box::new(file_error(
                        StatusCode::BAD_REQUEST,
                        format!("{} file '{}' is not valid UTF-8", kind.label(), entry.name),
                        &entry.name,
                    )));
                }
            }
        }
    }
    Ok(ReadTexts { files, target_bytes })
}

/// The ids of the mappings compiled into the live targets, without duplicates.
pub(crate) fn live_mapping_ids(app_state: &AppState) -> Vec<String> {
    let sources = app_state.app_config.sources.load();
    let mut ids = Vec::new();
    for source in &sources.sources {
        for target in &source.targets {
            if let Some(mappings) = target.mapping.load_full() {
                ids.extend(mappings.all.iter().map(|mapping| mapping.id.clone()));
            }
        }
    }
    ids.sort();
    ids.dedup();
    ids
}

/// The stored users a validation needs: template checks read them only when an
/// `api-proxy.yml` exists, so a broken user database cannot block template work
/// that never looks at the users.
async fn stored_users_for_validation(
    kind: ConfigFileKind,
    app_state: &AppState,
    ctx: &ConfigFilesContext,
) -> Result<Vec<TargetUser>, Box<Response>> {
    let needs_users =
        kind == ConfigFileKind::Template && tokio::fs::try_exists(&ctx.api_proxy_path).await.unwrap_or(true);
    if needs_users {
        stored_users(app_state).await
    } else {
        Ok(Vec::new())
    }
}

/// The accounts of the user database. Their filters can use templates like those of `api-proxy.yml`.
async fn stored_users(app_state: &AppState) -> Result<Vec<TargetUser>, Box<Response>> {
    let db_path = get_api_user_db_path(&app_state.app_config);
    if !tokio::fs::try_exists(&db_path).await.unwrap_or(true) {
        return Ok(Vec::new());
    }
    load_api_user(&app_state.app_config).await.map_err(|err| {
        error!("Failed to load the user database for the template check: {err}");
        Box::new(internal_server_error!())
    })
}

async fn run_validation(
    kind: ConfigFileKind,
    ctx: &ConfigFilesContext,
    texts: ReadTexts,
    replaced_name: &str,
    hdhr: Option<HdHomeRunDeviceOverview>,
    live_ids: Vec<String>,
    stored_users: Vec<TargetUser>,
) -> Result<(), Box<Response>> {
    let previous_text = String::from_utf8(texts.target_bytes).ok();
    let files = texts.files;
    let sources_path = ctx.sources_path.clone();
    let template_path = ctx.template_path.clone();
    let mapping_path = ctx.mapping_path.clone();
    let api_proxy_path = ctx.api_proxy_path.clone();
    let replaced_name = replaced_name.to_string();
    let validation = tokio::task::spawn_blocking(move || {
        let mut redaction_texts = related_texts(&sources_path, &template_path);
        if kind == ConfigFileKind::Template {
            redaction_texts.extend(file_texts_at(&mapping_path));
            redaction_texts.extend(std::fs::read_to_string(&api_proxy_path));
        }
        redaction_texts.extend(previous_text.clone());
        redaction_texts.extend(files.iter().map(|(_, _, text)| text.clone()));
        let result = match kind {
            ConfigFileKind::Mapping => super::v1_api_mapping_files::validate_mapping_set(
                &super::v1_api_mapping_files::MappingValidationInput {
                    files,
                    replaced_name,
                    replaced_previous_text: previous_text,
                    live_mapping_ids: live_ids,
                    template_path,
                    sources_path,
                    hdhr,
                },
            ),
            ConfigFileKind::Template => super::v1_api_template_files::validate_template_set(
                &super::v1_api_template_files::TemplateValidationInput {
                    files,
                    replaced_name,
                    sources_path,
                    mapping_path,
                    api_proxy_path,
                    stored_users,
                    hdhr,
                },
            ),
        };
        result.map_err(|mut err| {
            err.message = redact_env_values(&err.message, &redaction_texts);
            err
        })
    });
    match validation.await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(Box::new(error_response(
            StatusCode::BAD_REQUEST,
            ConfigFileErrorDto {
                error: err.message,
                file: err.file,
                line: err.line,
                column: err.column,
                in_script: err.in_script,
                hash: None,
            },
        ))),
        Err(err) => {
            error!("{} validation failed: {err}", kind.title());
            Err(Box::new(internal_server_error!()))
        }
    }
}

pub(crate) fn check_text_size(kind: ConfigFileKind, text: &str) -> Result<(), Box<Response>> {
    if text.len() > MAX_CONFIG_FILE_TEXT_BYTES {
        Err(Box::new(plain_error(
            StatusCode::BAD_REQUEST,
            format!(
                "{} file text is too large: {} bytes, at most {MAX_CONFIG_FILE_TEXT_BYTES} are allowed",
                kind.label(),
                text.len()
            ),
        )))
    } else {
        Ok(())
    }
}

/// Writes the previous file content back after a failed reload. The atomic
/// write replaces the file, so its former mode is restored on Unix.
async fn restore_previous_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    let former_mode = {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path).ok().map(|metadata| metadata.permissions().mode() & 0o777)
    };
    // Private until the former mode is back, the file can hold secrets.
    tuliprox_core::utils::write_file_atomic_owner_only(path, bytes).await?;
    #[cfg(unix)]
    if let Some(mode) = former_mode {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

struct ReloadRollback<'a> {
    kind: ConfigFileKind,
    app_state: &'a Arc<AppState>,
    ctx: &'a ConfigFilesContext,
    entry: &'a ConfigFileEntry,
    name: &'a str,
    new_text: &'a str,
    current_bytes: &'a [u8],
    all_texts: Vec<String>,
}

async fn load_kind(
    kind: ConfigFileKind,
    app_state: &Arc<AppState>,
    announce: bool,
) -> Result<(), shared::error::TuliproxError> {
    match kind {
        ConfigFileKind::Mapping => {
            let sources_reloaded = ConfigFile::load_mapping(app_state).await?;
            if announce {
                ConfigFile::announce_mapping_load(app_state, sources_reloaded);
            }
            Ok(())
        }
        ConfigFileKind::Template => {
            ConfigFile::load_sources(app_state).await?;
            if announce {
                app_state.event_manager.send_event(EventMessage::ConfigChange(ConfigType::Template));
            }
            Ok(())
        }
    }
}

/// Reloads after a save. A template save marks the written bytes as an
/// internal write, so the file watcher does not reload the same content a
/// second time; an external edit still differs and reloads.
async fn reload_or_rollback(input: ReloadRollback<'_>) -> Result<(), String> {
    let ReloadRollback { kind, app_state, ctx, entry, name, new_text, current_bytes, all_texts } = input;
    match load_kind(kind, app_state, true).await {
        Ok(()) => {
            if kind == ConfigFileKind::Template {
                app_state.app_config.file_locks.mark_internal_write_content(&entry.path, new_text.as_bytes()).await;
            }
            Ok(())
        }
        Err(err) => {
            let mut texts = all_texts;
            texts.extend(related_texts(&ctx.sources_path, &ctx.template_path));
            if kind == ConfigFileKind::Template {
                texts.extend(file_texts_at(&ctx.mapping_path));
                texts.extend(std::fs::read_to_string(&ctx.api_proxy_path));
            }
            texts.extend(String::from_utf8(current_bytes.to_vec()));
            let message = redact_env_values(&err.to_string(), &texts);
            let reloads = match kind {
                ConfigFileKind::Mapping => "mappings",
                ConfigFileKind::Template => "templates",
            };
            error!("Failed to reload {reloads} after saving '{name}': {message}");
            if let Err(restore_err) = restore_previous_file(&entry.path, current_bytes).await {
                error!("Failed to restore {} file '{name}': {restore_err}", kind.label());
                Err(format!(
                    "{} file '{name}' could not be loaded and the previous file could not be written back",
                    kind.title()
                ))
            } else {
                if kind == ConfigFileKind::Template {
                    app_state.app_config.file_locks.mark_internal_write_content(&entry.path, current_bytes).await;
                }
                match load_kind(kind, app_state, false).await {
                    Err(reload_err) => {
                        let message = redact_env_values(&reload_err.to_string(), &texts);
                        error!("Failed to reload restored {} file '{name}': {message}", kind.label());
                        Err(format!(
                            "{} file '{name}' could not be loaded; the previous file was written back, but reloading it failed",
                            kind.title()
                        ))
                    }
                    Ok(()) => Err(format!(
                        "{} file '{name}' could not be loaded, the previous file was restored",
                        kind.title()
                    )),
                }
            }
        }
    }
}

fn names_json_field(kind: ConfigFileKind) -> &'static str {
    match kind {
        ConfigFileKind::Mapping => "mapping_ids",
        ConfigFileKind::Template => "template_names",
    }
}

fn file_names(kind: ConfigFileKind, text: &str) -> Vec<String> {
    match kind {
        ConfigFileKind::Mapping => tuliprox_core::utils::parse_mappings_text(text, false)
            .map(|dto| dto.mappings.mapping.iter().map(|mapping| mapping.id.clone()).collect())
            .unwrap_or_default(),
        ConfigFileKind::Template => tuliprox_core::utils::parse_templates_text(text, false)
            .map(|dto| dto.templates.iter().map(|template| template.name.clone()).collect())
            .unwrap_or_default(),
    }
}

async fn list_files(kind: ConfigFileKind, app_state: &Arc<AppState>) -> Response {
    let ctx = config_files_context(app_state);
    let entries = match list_entries(kind, kind.path(&ctx)).await {
        Ok(entries) => entries,
        Err(response) => return *response,
    };
    let names_field = names_json_field(kind);
    let mut files = Vec::with_capacity(entries.len());
    let root = containment_root(kind.path(&ctx));
    // A link that leaves the directory is loaded by the config, but its content is not served.
    for entry in entries.iter().filter(|entry| resolves_inside(&entry.path, &root)) {
        let bytes = match tokio::fs::read(&entry.path).await {
            Ok(bytes) => bytes,
            Err(err) => {
                error!("Failed to read {} file '{}': {err}", kind.label(), entry.name);
                files.push(serde_json::json!({
                    "name": entry.name, "text": "", "hash": "", (names_field): [], "unreadable": true
                }));
                continue;
            }
        };
        let hash = hash_of(&bytes);
        // One file that is not valid UTF-8 marks only itself unreadable; the others stay usable.
        let Ok(text) = String::from_utf8(bytes) else {
            files.push(serde_json::json!({
                "name": entry.name, "text": "", "hash": hash, (names_field): [], "unreadable": true
            }));
            continue;
        };
        let names = file_names(kind, &text);
        files.push(serde_json::json!({
            "name": entry.name, "text": text, "hash": hash, (names_field): names, "unreadable": false
        }));
    }
    Json(files).into_response()
}

async fn save_file(kind: ConfigFileKind, app_state: &Arc<AppState>, name: &str, text: &str, hash: &str) -> Response {
    if let Err(response) = check_text_size(kind, text) {
        return *response;
    }
    let _save_lock = app_state.app_config.file_locks.write_lock_str(CONFIG_SOURCES_SAVE_LOCK).await;
    let ctx = config_files_context(app_state);
    let (entry, entries) = match resolve_entry(kind, &ctx, name).await {
        Ok(resolved) => resolved,
        Err(response) => return *response,
    };
    let _file_lock = app_state.app_config.file_locks.write_lock(&entry.path).await;
    let texts = match read_texts(kind, &entries, &entry, text).await {
        Ok(texts) => texts,
        Err(response) => return *response,
    };
    let current_hash = hash_of(&texts.target_bytes);
    if current_hash != hash {
        return conflict_response(kind, name, &current_hash);
    }
    let current_bytes = texts.target_bytes.clone();
    let all_texts: Vec<String> = texts.files.iter().map(|(_, _, text)| text.clone()).collect();
    let hdhr = app_state.app_config.config.load().get_hdhr_device_overview();
    let live_ids = match kind {
        ConfigFileKind::Mapping => live_mapping_ids(app_state),
        ConfigFileKind::Template => Vec::new(),
    };
    let stored_users = match stored_users_for_validation(kind, app_state, &ctx).await {
        Ok(users) => users,
        Err(response) => return *response,
    };
    if let Err(response) = run_validation(kind, &ctx, texts, name, hdhr, live_ids, stored_users).await {
        return *response;
    }

    let path_str = entry.path.to_string_lossy().into_owned();
    let default_name =
        entry.path.file_name().map_or_else(|| name.to_string(), |value| value.to_string_lossy().into_owned());
    if let Err(err) =
        crate::config_loader::write_config_text_file(&path_str, &ctx.backup_dir, text, &default_name, None).await
    {
        let message = redact_env_values(&err.to_string(), &all_texts);
        error!("Failed to save {} file '{name}': {message}", kind.label());
        return plain_error(StatusCode::INTERNAL_SERVER_ERROR, message);
    }

    let rollback = ReloadRollback {
        kind,
        app_state,
        ctx: &ctx,
        entry: &entry,
        name,
        new_text: text,
        current_bytes: &current_bytes,
        all_texts,
    };
    if let Err(answer) = reload_or_rollback(rollback).await {
        return plain_error(StatusCode::INTERNAL_SERVER_ERROR, answer);
    }
    Json(ConfigFileSavedDto { name: name.to_string(), hash: hash_of(text.as_bytes()) }).into_response()
}

async fn check_file(
    kind: ConfigFileKind,
    app_state: &Arc<AppState>,
    name: &str,
    text: &str,
    hash: Option<&str>,
) -> Response {
    if let Err(response) = check_text_size(kind, text) {
        return *response;
    }
    let _save_lock = app_state.app_config.file_locks.write_lock_str(CONFIG_SOURCES_SAVE_LOCK).await;
    let ctx = config_files_context(app_state);
    let (entry, entries) = match resolve_entry(kind, &ctx, name).await {
        Ok(resolved) => resolved,
        Err(response) => return *response,
    };
    let texts = match read_texts(kind, &entries, &entry, text).await {
        Ok(texts) => texts,
        Err(response) => return *response,
    };
    if let Some(hash) = hash {
        let current_hash = hash_of(&texts.target_bytes);
        if current_hash != hash {
            return conflict_response(kind, name, &current_hash);
        }
    }
    let hdhr = app_state.app_config.config.load().get_hdhr_device_overview();
    let live_ids = match kind {
        ConfigFileKind::Mapping => live_mapping_ids(app_state),
        ConfigFileKind::Template => Vec::new(),
    };
    let stored_users = match stored_users_for_validation(kind, app_state, &ctx).await {
        Ok(users) => users,
        Err(response) => return *response,
    };
    if let Err(response) = run_validation(kind, &ctx, texts, name, hdhr, live_ids, stored_users).await {
        return *response;
    }
    Json(ConfigFileCheckResultDto { valid: true }).into_response()
}

pub(crate) fn register_config_files(kind: ConfigFileKind, router: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    let prefix = kind.route_prefix();
    let mut router = router
        .route(
            prefix,
            get(move |State(app_state): State<Arc<AppState>>| async move { list_files(kind, &app_state).await }),
        )
        .route(
            format!("{prefix}/check").as_str(),
            post(move |State(app_state): State<Arc<AppState>>, Json(dto): Json<ConfigFileCheckDto>| async move {
                check_file(kind, &app_state, &dto.name, &dto.text, dto.hash.as_deref()).await
            }),
        );
    if kind == ConfigFileKind::Mapping {
        router = router.route(format!("{prefix}/test").as_str(), post(super::v1_api_mapping_files::mapping_test_run));
    }
    router
        .route(
            format!("{prefix}/{{*name}}").as_str(),
            put(
                move |State(app_state): State<Arc<AppState>>,
                      Path(name): Path<String>,
                      Json(dto): Json<ConfigFileSaveDto>| async move {
                    save_file(kind, &app_state, &name, &dto.text, &dto.hash).await
                },
            ),
        )
        .layer(DefaultBodyLimit::max(MAX_CONFIG_FILE_BODY_BYTES))
}

pub(crate) fn register_config_files_with_permissions(
    kind: ConfigFileKind,
    app_state: &Arc<AppState>,
) -> Router<Arc<AppState>> {
    let prefix = kind.route_prefix();
    let read = Router::new()
        .route(prefix, get(move |State(state): State<Arc<AppState>>| async move { list_files(kind, &state).await }))
        .layer(permission_layer!(app_state, Permission::ConfigRead));
    let mut write = Router::new().route(
        format!("{prefix}/check").as_str(),
        post(move |State(state): State<Arc<AppState>>, Json(dto): Json<ConfigFileCheckDto>| async move {
            check_file(kind, &state, &dto.name, &dto.text, dto.hash.as_deref()).await
        }),
    );
    if kind == ConfigFileKind::Mapping {
        write = write.route(format!("{prefix}/test").as_str(), post(super::v1_api_mapping_files::mapping_test_run));
    }
    let write = write
        .route(
            format!("{prefix}/{{*name}}").as_str(),
            put(
                move |State(state): State<Arc<AppState>>,
                      Path(name): Path<String>,
                      Json(dto): Json<ConfigFileSaveDto>| async move {
                    save_file(kind, &state, &name, &dto.text, &dto.hash).await
                },
            ),
        )
        .layer(permission_layer!(app_state, Permission::ConfigWrite))
        .layer(DefaultBodyLimit::max(MAX_CONFIG_FILE_BODY_BYTES));
    Router::new().merge(read).merge(write)
}
