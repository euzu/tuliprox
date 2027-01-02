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
    extract::{DefaultBodyLimit, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use log::error;
use shared::{
    model::{
        permission::Permission, ConfigFileChangeDto, ConfigFileChangesDto, ConfigFileCheckDto,
        ConfigFileCheckResultDto, ConfigFileErrorDto, ConfigFileSaveDto, ConfigFileSavedDto, ConfigType,
        HdHomeRunDeviceOverview, SourcesConfigDto,
    },
    utils::CONSTANTS,
};
use std::{
    collections::{HashMap, HashSet},
    path::{Component, PathBuf},
    sync::Arc,
};
use tuliprox_core::utils::{exchange_files, move_file_to_free_name, rename_to_free_name};

/// Largest accepted config file text, in bytes.
pub(crate) const MAX_CONFIG_FILE_TEXT_BYTES: usize = 1024 * 1024;
/// Largest accepted request body, in bytes. The JSON body carries the text
/// escaped, so it may exceed the text limit itself.
pub(crate) const MAX_CONFIG_FILE_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Longest accepted relative file name, in bytes.
pub(crate) const MAX_CONFIG_FILE_NAME_BYTES: usize = 200;
/// Longest accepted name without its directories. A backup adds 107 bytes, and most file systems stop at 255.
const MAX_CONFIG_FILE_BASE_NAME_BYTES: usize = 140;
/// Largest number of operations in one batch change request.
pub(crate) const MAX_CONFIG_FILE_CHANGES: usize = 50;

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

/// A client supplied name is relative, uses `/` as separator and never leaves the directory. The name of an existing
/// file has no further rule, because a single configured file can have any extension.
fn is_well_formed_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('\\')
        && !name.contains('\0')
        && std::path::Path::new(name).components().all(|component| matches!(component, Component::Normal(_)))
}

/// The name of a new file also has to be one that the directory listing finds again.
fn is_well_formed_new_name(name: &str) -> bool {
    let path = std::path::Path::new(name);
    is_well_formed_name(name)
        && name.len() <= MAX_CONFIG_FILE_NAME_BYTES
        && path.extension().is_some_and(|ext| ext == "yml" || ext == "yaml")
        && path.file_name().is_some_and(|base| base.len() <= MAX_CONFIG_FILE_BASE_NAME_BYTES)
        && name
            .split('/')
            .all(|segment| !segment.is_empty() && !tuliprox_core::utils::is_ignored_config_entry_name(segment))
}

fn join_relative_path(root: &std::path::Path, name: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for segment in name.split('/') {
        path.push(segment);
    }
    path
}

async fn is_symlink(path: &std::path::Path) -> bool {
    tokio::fs::symlink_metadata(path).await.is_ok_and(|meta| meta.file_type().is_symlink())
}

async fn has_case_insensitive_entry(dir: &std::path::Path, target_file_name: &str) -> bool {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return false;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry.file_name().to_string_lossy().eq_ignore_ascii_case(target_file_name) {
            return true;
        }
    }
    false
}

/// The directory a file must stay inside: the configured directory,
/// or the parent of the configured file for a single file configuration.
async fn containment_root(path: &str) -> PathBuf {
    let path = PathBuf::from(path);
    if tokio::fs::metadata(&path).await.is_ok_and(|meta| meta.is_dir()) {
        path
    } else {
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), std::path::Path::to_path_buf)
    }
}

/// True when `entry` resolves (symlinks followed) inside `root`.
async fn resolves_inside(entry: &std::path::Path, root: &std::path::Path) -> bool {
    match tokio::join!(tokio::fs::canonicalize(entry), tokio::fs::canonicalize(root)) {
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
    let root = containment_root(kind.path(ctx)).await;
    if !resolves_inside(&entry.path, &root).await {
        return Err(Box::new(file_error(
            StatusCode::BAD_REQUEST,
            format!("{} file '{name}' resolves outside the {} directory", kind.label(), kind.label()),
            name,
        )));
    }
    // Write through a link inside the directory instead of replacing it with a file.
    if let Ok(resolved) = tokio::fs::canonicalize(&entry.path).await {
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
        let same_file = tokio::fs::canonicalize(&entry.path).await.is_ok_and(|path| path == replaced.path);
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

struct ValidationRequest<'a> {
    kind: ConfigFileKind,
    ctx: &'a ConfigFilesContext,
    files: Vec<(String, PathBuf, String)>,
    replaced_names: Vec<String>,
    replaced_previous_texts: Vec<Option<String>>,
    hdhr: Option<HdHomeRunDeviceOverview>,
    live_ids: Vec<String>,
    stored_users: Vec<TargetUser>,
}

/// Fails closed: without the complete list of texts an error message could quote a secret.
async fn joined_redaction_texts(task: tokio::task::JoinHandle<Vec<String>>) -> Result<Vec<String>, Box<Response>> {
    task.await.map_err(|err| {
        error!("Failed to collect the texts to redact: {err}");
        Box::new(internal_server_error!())
    })
}

async fn collect_redaction_texts(
    kind: ConfigFileKind,
    ctx: &ConfigFilesContext,
    extra: Vec<String>,
) -> Result<Vec<String>, Box<Response>> {
    let sources_path = ctx.sources_path.clone();
    let template_path = ctx.template_path.clone();
    let mapping_path = ctx.mapping_path.clone();
    let api_proxy_path = ctx.api_proxy_path.clone();
    joined_redaction_texts(tokio::task::spawn_blocking(move || {
        let mut texts = related_texts(&sources_path, &template_path);
        if kind == ConfigFileKind::Template {
            texts.extend(file_texts_at(&mapping_path));
            texts.extend(std::fs::read_to_string(&api_proxy_path));
        }
        texts.extend(extra);
        texts
    }))
    .await
}

async fn run_validation(req: ValidationRequest<'_>) -> Result<(), Box<Response>> {
    let ValidationRequest { kind, ctx, files, replaced_names, replaced_previous_texts, hdhr, live_ids, stored_users } =
        req;
    let sources_path = ctx.sources_path.clone();
    let template_path = ctx.template_path.clone();
    let mapping_path = ctx.mapping_path.clone();
    let api_proxy_path = ctx.api_proxy_path.clone();
    let validation = tokio::task::spawn_blocking(move || {
        let mut redaction_texts = related_texts(&sources_path, &template_path);
        if kind == ConfigFileKind::Template {
            redaction_texts.extend(file_texts_at(&mapping_path));
            redaction_texts.extend(std::fs::read_to_string(&api_proxy_path));
        }
        redaction_texts.extend(replaced_previous_texts.iter().flatten().cloned());
        redaction_texts.extend(files.iter().map(|(_, _, text)| text.clone()));
        let result = match kind {
            ConfigFileKind::Mapping => super::v1_api_mapping_files::validate_mapping_set(
                &super::v1_api_mapping_files::MappingValidationInput {
                    files,
                    replaced_names,
                    replaced_previous_texts,
                    live_mapping_ids: live_ids,
                    template_path,
                    sources_path,
                    hdhr,
                },
            ),
            ConfigFileKind::Template => super::v1_api_template_files::validate_template_set(
                &super::v1_api_template_files::TemplateValidationInput {
                    files,
                    replaced_names,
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

#[cfg(unix)]
async fn file_mode(path: &std::path::Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt as _;
    tokio::fs::metadata(path).await.ok().map(|metadata| metadata.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
async fn file_mode(_path: &std::path::Path) -> Option<u32> { None }

/// Writes the previous file content back after a failed change or reload.
/// The atomic write replaces the file, so its former mode is restored on Unix.
async fn restore_previous_file(path: &std::path::Path, bytes: &[u8], former_mode: Option<u32>) -> std::io::Result<()> {
    // Private until the former mode is back, the file can hold secrets.
    tuliprox_core::utils::write_file_atomic_owner_only(path, bytes).await?;
    #[cfg(unix)]
    if let Some(mode) = former_mode {
        use std::os::unix::fs::PermissionsExt as _;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).await?;
    }
    #[cfg(not(unix))]
    let _ = former_mode;
    Ok(())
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

fn build_file_list_entry(
    kind: ConfigFileKind,
    name: &str,
    text: String,
    hash: &str,
    unreadable: bool,
) -> serde_json::Value {
    let names_field = names_json_field(kind);
    let names = if unreadable { Vec::new() } else { file_names(kind, &text) };
    serde_json::json!({
        "name": name,
        "text": if unreadable { String::new() } else { text },
        "hash": hash,
        (names_field): names,
        "unreadable": unreadable,
    })
}

#[derive(serde::Deserialize)]
pub(crate) struct ConfigFileListQuery {
    /// Read only this one file, by the name a full list returned.
    name: Option<String>,
}

async fn list_files(kind: ConfigFileKind, app_state: &Arc<AppState>, only_name: Option<&str>) -> Response {
    let ctx = config_files_context(app_state);
    let entries = match list_entries(kind, kind.path(&ctx)).await {
        Ok(entries) => entries,
        Err(response) => return *response,
    };
    let mut files = Vec::with_capacity(entries.len());
    let root = containment_root(kind.path(&ctx)).await;
    // A link that leaves the directory is loaded by the config, but its content is not served.
    let wanted = |entry: &&ConfigFileEntry| only_name.is_none_or(|name| entry.name == name);
    for entry in entries.iter().filter(wanted) {
        if !resolves_inside(&entry.path, &root).await {
            continue;
        }
        let bytes = match tokio::fs::read(&entry.path).await {
            Ok(bytes) => bytes,
            Err(err) => {
                error!("Failed to read {} file '{}': {err}", kind.label(), entry.name);
                files.push(build_file_list_entry(kind, &entry.name, String::new(), "", true));
                continue;
            }
        };
        let hash = hash_of(&bytes);
        // One file that is not valid UTF-8 marks only itself unreadable; the others stay usable.
        let Ok(text) = String::from_utf8(bytes) else {
            files.push(build_file_list_entry(kind, &entry.name, String::new(), &hash, true));
            continue;
        };
        files.push(build_file_list_entry(kind, &entry.name, text, &hash, false));
    }
    if let Some(name) = only_name.filter(|_| files.is_empty()) {
        return file_error(StatusCode::NOT_FOUND, format!("unknown {} file '{name}'", kind.label()), name)
            .into_response();
    }
    Json(files).into_response()
}

fn validate_change_requests(kind: ConfigFileKind, changes: &[ConfigFileChangeDto]) -> Result<(), Box<Response>> {
    if changes.is_empty() {
        return Err(Box::new(plain_error(StatusCode::BAD_REQUEST, "no changes provided".to_string())));
    }
    if changes.len() > MAX_CONFIG_FILE_CHANGES {
        return Err(Box::new(plain_error(
            StatusCode::BAD_REQUEST,
            format!("too many changes: {}, at most {MAX_CONFIG_FILE_CHANGES} are allowed", changes.len()),
        )));
    }
    let mut seen_names: HashSet<&str> = HashSet::new();
    let mut seen_targets_ci: HashSet<String> = HashSet::new();
    let check_name = |name: &str, is_well_formed: fn(&str) -> bool| {
        if !is_well_formed(name) {
            return Err(Box::new(file_error(
                StatusCode::BAD_REQUEST,
                format!("invalid {} file name '{name}'", kind.label()),
                name,
            )));
        }
        Ok(())
    };
    for change in changes {
        match change {
            ConfigFileChangeDto::Create { name, text } => {
                check_name(name, is_well_formed_new_name)?;
                check_text_size(kind, text)?;
                if !seen_names.insert(name.as_str()) || !seen_targets_ci.insert(name.to_ascii_lowercase()) {
                    return Err(Box::new(file_error(
                        StatusCode::BAD_REQUEST,
                        format!("{} file '{name}' appears more than once in one request", kind.label()),
                        name,
                    )));
                }
            }
            ConfigFileChangeDto::Save { name, text, .. } => {
                check_name(name, is_well_formed_name)?;
                check_text_size(kind, text)?;
                if !seen_names.insert(name.as_str()) {
                    return Err(Box::new(file_error(
                        StatusCode::BAD_REQUEST,
                        format!("{} file '{name}' appears more than once in one request", kind.label()),
                        name,
                    )));
                }
            }
            ConfigFileChangeDto::Rename { name, to, .. } => {
                check_name(name, is_well_formed_name)?;
                check_name(to, is_well_formed_new_name)?;
                if !seen_names.insert(name.as_str())
                    || !seen_names.insert(to.as_str())
                    || !seen_targets_ci.insert(to.to_ascii_lowercase())
                {
                    return Err(Box::new(file_error(
                        StatusCode::BAD_REQUEST,
                        format!("{} file '{to}' appears more than once in one request", kind.label()),
                        to,
                    )));
                }
            }
            ConfigFileChangeDto::Delete { name, .. } => {
                check_name(name, is_well_formed_name)?;
                if !seen_names.insert(name.as_str()) {
                    return Err(Box::new(file_error(
                        StatusCode::BAD_REQUEST,
                        format!("{} file '{name}' appears more than once in one request", kind.label()),
                        name,
                    )));
                }
            }
        }
    }
    Ok(())
}

enum PlannedOp {
    Create { name: String, logical_path: PathBuf, text: String },
    Save { name: String, write_path: PathBuf, text: String, hash: String },
    Rename { name: String, from_path: PathBuf, to: String, to_path: PathBuf, hash: String },
    Delete { name: String, path: PathBuf, hash: String },
}

async fn check_new_target_path(
    kind: ConfigFileKind,
    root: &std::path::Path,
    entries: &[ConfigFileEntry],
    target_name: &str,
) -> Result<PathBuf, Box<Response>> {
    let target_path = join_relative_path(root, target_name);
    let Some(parent) = target_path.parent() else {
        return Err(Box::new(file_error(
            StatusCode::BAD_REQUEST,
            format!("invalid {} file name '{target_name}'", kind.label()),
            target_name,
        )));
    };
    if !tokio::fs::metadata(parent).await.is_ok_and(|meta| meta.is_dir()) {
        return Err(Box::new(file_error(
            StatusCode::BAD_REQUEST,
            format!("parent directory for {} file '{target_name}' does not exist", kind.label()),
            target_name,
        )));
    }
    // The loader does not follow links to directories.
    for dir in parent.ancestors().take_while(|dir| *dir != root) {
        if is_symlink(dir).await {
            return Err(Box::new(file_error(
                StatusCode::BAD_REQUEST,
                format!("the directory of {} file '{target_name}' is a symlink", kind.label()),
                target_name,
            )));
        }
    }
    if !resolves_inside(parent, root).await {
        return Err(Box::new(file_error(
            StatusCode::BAD_REQUEST,
            format!("{} file '{target_name}' resolves outside the {} directory", kind.label(), kind.label()),
            target_name,
        )));
    }
    let file_name = target_path.file_name().and_then(|value| value.to_str()).unwrap_or_default();
    if entries.iter().any(|entry| entry.name.eq_ignore_ascii_case(target_name))
        || tokio::fs::symlink_metadata(&target_path).await.is_ok()
        || has_case_insensitive_entry(parent, file_name).await
    {
        return Err(Box::new(file_error(
            StatusCode::CONFLICT,
            format!("{} file '{target_name}' already exists", kind.label()),
            target_name,
        )));
    }
    Ok(target_path)
}

async fn check_existing_entry(
    kind: ConfigFileKind,
    root: &std::path::Path,
    entries: &[ConfigFileEntry],
    name: &str,
    symlink_action: Option<&str>,
) -> Result<ConfigFileEntry, Box<Response>> {
    let Some(entry) = entries.iter().find(|candidate| candidate.name == name).cloned() else {
        return Err(Box::new(file_error(
            StatusCode::NOT_FOUND,
            format!("unknown {} file '{name}'", kind.label()),
            name,
        )));
    };
    if let Some(action) = symlink_action {
        if is_symlink(&entry.path).await {
            return Err(Box::new(file_error(
                StatusCode::BAD_REQUEST,
                format!("{} file '{name}' is a symlink and cannot be {action}", kind.label()),
                name,
            )));
        }
    }
    if !resolves_inside(&entry.path, root).await {
        return Err(Box::new(file_error(
            StatusCode::BAD_REQUEST,
            format!("{} file '{name}' resolves outside the {} directory", kind.label(), kind.label()),
            name,
        )));
    }
    Ok(entry)
}

async fn resolve_change_plan(
    kind: ConfigFileKind,
    ctx: &ConfigFilesContext,
    changes: &[ConfigFileChangeDto],
) -> Result<(Vec<ConfigFileEntry>, Vec<PlannedOp>, PathBuf), Box<Response>> {
    let configured_path = kind.path(ctx);
    let has_dir_only_op = changes.iter().any(|change| !matches!(change, ConfigFileChangeDto::Save { .. }));
    if has_dir_only_op && !tokio::fs::metadata(configured_path).await.is_ok_and(|meta| meta.is_dir()) {
        return Err(Box::new(plain_error(
            StatusCode::BAD_REQUEST,
            format!("{} configuration must be a directory to create, rename, or delete files", kind.label()),
        )));
    }
    let entries = list_entries(kind, configured_path).await?;
    let root = containment_root(configured_path).await;
    let mut ops = Vec::with_capacity(changes.len());
    let mut touched_canonical: HashSet<PathBuf> = HashSet::new();
    let mut deleted_names: HashSet<String> = HashSet::new();
    let mut created_count = 0usize;
    for change in changes {
        match change {
            ConfigFileChangeDto::Create { name, text } => {
                let logical_path = check_new_target_path(kind, &root, &entries, name).await?;
                created_count += 1;
                ops.push(PlannedOp::Create { name: name.clone(), logical_path, text: text.clone() });
            }
            ConfigFileChangeDto::Save { name, text, hash } => {
                let entry = check_existing_entry(kind, &root, &entries, name, None).await?;
                let write_path = tokio::fs::canonicalize(&entry.path).await.unwrap_or_else(|_| entry.path.clone());
                if !touched_canonical.insert(write_path.clone()) {
                    return Err(Box::new(file_error(
                        StatusCode::BAD_REQUEST,
                        format!("{} file '{name}' is changed more than once in one request", kind.label()),
                        name,
                    )));
                }
                ops.push(PlannedOp::Save { name: name.clone(), write_path, text: text.clone(), hash: hash.clone() });
            }
            ConfigFileChangeDto::Rename { name, to, hash } => {
                let entry = check_existing_entry(kind, &root, &entries, name, Some("renamed")).await?;
                let canonical = tokio::fs::canonicalize(&entry.path).await.unwrap_or_else(|_| entry.path.clone());
                if !touched_canonical.insert(canonical) {
                    return Err(Box::new(file_error(
                        StatusCode::BAD_REQUEST,
                        format!("{} file '{name}' is changed more than once in one request", kind.label()),
                        name,
                    )));
                }
                let to_path = check_new_target_path(kind, &root, &entries, to).await?;
                ops.push(PlannedOp::Rename {
                    name: name.clone(),
                    from_path: entry.path,
                    to: to.clone(),
                    to_path,
                    hash: hash.clone(),
                });
            }
            ConfigFileChangeDto::Delete { name, hash } => {
                let entry = check_existing_entry(kind, &root, &entries, name, Some("deleted")).await?;
                let canonical = tokio::fs::canonicalize(&entry.path).await.unwrap_or_else(|_| entry.path.clone());
                if !touched_canonical.insert(canonical) {
                    return Err(Box::new(file_error(
                        StatusCode::BAD_REQUEST,
                        format!("{} file '{name}' is changed more than once in one request", kind.label()),
                        name,
                    )));
                }
                deleted_names.insert(name.clone());
                ops.push(PlannedOp::Delete { name: name.clone(), path: entry.path, hash: hash.clone() });
            }
        }
    }
    if !deleted_names.is_empty() {
        let mut surviving = 0usize;
        for entry in &entries {
            if !deleted_names.contains(&entry.name) && resolves_inside(&entry.path, &root).await {
                surviving += 1;
            }
        }
        if surviving + created_count == 0 {
            return Err(Box::new(plain_error(
                StatusCode::BAD_REQUEST,
                format!("cannot delete the last remaining {} file", kind.label()),
            )));
        }
    }
    Ok((entries, ops, root))
}

async fn lock_sort_key(path: &std::path::Path) -> PathBuf {
    if let Ok(canonical) = tokio::fs::canonicalize(path).await {
        return canonical;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if let Ok(canonical_parent) = tokio::fs::canonicalize(parent).await {
            return canonical_parent.join(name);
        }
    }
    path.to_path_buf()
}

async fn acquire_write_locks(app_state: &AppState, ops: &[PlannedOp]) -> Vec<tuliprox_core::utils::FileWriteGuard> {
    let mut paths: Vec<(PathBuf, PathBuf)> = Vec::new();
    for op in ops {
        match op {
            PlannedOp::Create { logical_path, .. } => {
                paths.push((lock_sort_key(logical_path).await, logical_path.clone()));
            }
            PlannedOp::Save { write_path, .. } => paths.push((lock_sort_key(write_path).await, write_path.clone())),
            PlannedOp::Rename { from_path, to_path, .. } => {
                paths.push((lock_sort_key(from_path).await, from_path.clone()));
                paths.push((lock_sort_key(to_path).await, to_path.clone()));
            }
            PlannedOp::Delete { path, .. } => paths.push((lock_sort_key(path).await, path.clone())),
        }
    }
    paths.sort_by(|a, b| a.0.cmp(&b.0));
    paths.dedup_by(|a, b| a.0 == b.0);
    let mut guards = Vec::with_capacity(paths.len());
    for (_, path) in paths {
        guards.push(app_state.app_config.file_locks.write_lock(&path).await);
    }
    guards
}

enum FileMutation {
    Create { path: PathBuf, text: String },
    Save { write_path: PathBuf, text: String, previous_bytes: Vec<u8>, previous_mode: Option<u32> },
    Rename { from_path: PathBuf, to_path: PathBuf, bytes: Vec<u8> },
    Delete { path: PathBuf, previous_bytes: Vec<u8>, previous_mode: Option<u32> },
}

struct PreparedChanges {
    validation_files: Vec<(String, PathBuf, String)>,
    response_items: Vec<serde_json::Value>,
    replaced_names: Vec<String>,
    replaced_previous_texts: Vec<Option<String>>,
    mutations: Vec<FileMutation>,
    all_texts: Vec<String>,
}

async fn read_entry_bytes(kind: ConfigFileKind, entries: &[ConfigFileEntry]) -> Result<Vec<Vec<u8>>, Box<Response>> {
    let mut all_bytes = Vec::with_capacity(entries.len());
    for entry in entries {
        match tokio::fs::read(&entry.path).await {
            Ok(bytes) => all_bytes.push(bytes),
            Err(err) => {
                error!("Failed to read {} file '{}': {err}", kind.label(), entry.name);
                return Err(Box::new(internal_server_error!()));
            }
        }
    }
    Ok(all_bytes)
}

fn verify_change_hashes(
    kind: ConfigFileKind,
    entries: &[ConfigFileEntry],
    entry_bytes: &[Vec<u8>],
    ops: &[PlannedOp],
) -> Result<(), Box<Response>> {
    let bytes_by_name: HashMap<&str, &[u8]> =
        entries.iter().zip(entry_bytes.iter()).map(|(entry, bytes)| (entry.name.as_str(), bytes.as_slice())).collect();
    for op in ops {
        let (name, expected_hash) = match op {
            PlannedOp::Create { .. } => continue,
            PlannedOp::Save { name, hash, .. }
            | PlannedOp::Rename { name, hash, .. }
            | PlannedOp::Delete { name, hash, .. } => (name.as_str(), hash.as_str()),
        };
        let bytes = bytes_by_name.get(name).copied().unwrap_or_default();
        let current_hash = hash_of(bytes);
        if current_hash != expected_hash {
            return Err(Box::new(conflict_response(kind, name, &current_hash)));
        }
    }
    Ok(())
}

async fn prepare_changes(
    kind: ConfigFileKind,
    entries: &[ConfigFileEntry],
    entry_bytes: Vec<Vec<u8>>,
    root: &std::path::Path,
    ops: &[PlannedOp],
) -> Result<PreparedChanges, Box<Response>> {
    verify_change_hashes(kind, entries, &entry_bytes, ops)?;

    let mut save_by_name: HashMap<&str, &PlannedOp> = HashMap::new();
    let mut save_by_canonical: HashMap<PathBuf, &str> = HashMap::new();
    let mut rename_by_name: HashMap<&str, &PlannedOp> = HashMap::new();
    let mut delete_by_name: HashMap<&str, &PlannedOp> = HashMap::new();
    for op in ops {
        match op {
            PlannedOp::Create { .. } => {}
            PlannedOp::Save { name, write_path, text, .. } => {
                save_by_name.insert(name.as_str(), op);
                save_by_canonical.insert(write_path.clone(), text.as_str());
            }
            PlannedOp::Rename { name, .. } => {
                rename_by_name.insert(name.as_str(), op);
            }
            PlannedOp::Delete { name, .. } => {
                delete_by_name.insert(name.as_str(), op);
            }
        }
    }

    // A link to a removed file would be listed here, but the loader could not open it.
    let mut removed_targets: HashSet<PathBuf> = HashSet::new();
    for entry in entries {
        if rename_by_name.contains_key(entry.name.as_str()) || delete_by_name.contains_key(entry.name.as_str()) {
            if let Ok(canonical) = tokio::fs::canonicalize(&entry.path).await {
                removed_targets.insert(canonical);
            }
        }
    }

    let decode_utf8 = |name: &str, bytes: Vec<u8>| -> Result<String, Box<Response>> {
        String::from_utf8(bytes).map_err(|_| {
            Box::new(file_error(
                StatusCode::BAD_REQUEST,
                format!("{} file '{name}' is not valid UTF-8", kind.label()),
                name,
            ))
        })
    };

    let mut new_entries: Vec<(String, PathBuf, String, bool)> = Vec::with_capacity(entries.len() + ops.len());
    let mut replaced_names = Vec::new();
    let mut replaced_previous_texts = Vec::new();
    let mut mutations = Vec::new();

    for (entry, bytes) in entries.iter().zip(entry_bytes) {
        let inside_root = resolves_inside(&entry.path, root).await;
        if let Some(PlannedOp::Save { write_path, text, .. }) = save_by_name.get(entry.name.as_str()) {
            let previous_mode = file_mode(write_path).await;
            replaced_names.push(entry.name.clone());
            replaced_previous_texts.push(String::from_utf8(bytes.clone()).ok());
            mutations.push(FileMutation::Save {
                write_path: write_path.clone(),
                text: text.clone(),
                previous_bytes: bytes,
                previous_mode,
            });
            new_entries.push((entry.name.clone(), entry.path.clone(), text.clone(), inside_root));
        } else if let Some(PlannedOp::Rename { to, to_path, .. }) = rename_by_name.get(entry.name.as_str()) {
            let text = decode_utf8(&entry.name, bytes.clone())?;
            replaced_names.push(to.clone());
            mutations.push(FileMutation::Rename { from_path: entry.path.clone(), to_path: to_path.clone(), bytes });
            new_entries.push((to.clone(), to_path.clone(), text, true));
        } else if let Some(PlannedOp::Delete { path, .. }) = delete_by_name.get(entry.name.as_str()) {
            let previous_mode = file_mode(path).await;
            replaced_previous_texts.push(String::from_utf8(bytes.clone()).ok());
            mutations.push(FileMutation::Delete { path: path.clone(), previous_bytes: bytes, previous_mode });
        } else {
            let canonical_entry = tokio::fs::canonicalize(&entry.path).await.ok();
            if let Some(alias_text) =
                canonical_entry.as_ref().and_then(|canonical| save_by_canonical.get(canonical).copied())
            {
                replaced_names.push(entry.name.clone());
                new_entries.push((entry.name.clone(), entry.path.clone(), alias_text.to_string(), inside_root));
            } else if is_symlink(&entry.path).await
                && canonical_entry.as_ref().is_some_and(|target| removed_targets.contains(target))
            {
                return Err(Box::new(file_error(
                    StatusCode::BAD_REQUEST,
                    format!("{} file '{}' is a link to a file that this change removes", kind.label(), entry.name),
                    &entry.name,
                )));
            } else {
                let text = decode_utf8(&entry.name, bytes)?;
                new_entries.push((entry.name.clone(), entry.path.clone(), text, inside_root));
            }
        }
    }

    for op in ops {
        if let PlannedOp::Create { name, logical_path, text } = op {
            replaced_names.push(name.clone());
            mutations.push(FileMutation::Create { path: logical_path.clone(), text: text.clone() });
            new_entries.push((name.clone(), logical_path.clone(), text.clone(), true));
        }
    }

    Ok(build_prepared_changes(kind, new_entries, replaced_names, replaced_previous_texts, mutations))
}

fn build_prepared_changes(
    kind: ConfigFileKind,
    mut new_entries: Vec<(String, PathBuf, String, bool)>,
    replaced_names: Vec<String>,
    replaced_previous_texts: Vec<Option<String>>,
    mutations: Vec<FileMutation>,
) -> PreparedChanges {
    new_entries.sort_by(|a, b| tuliprox_core::utils::cmp_config_yaml_paths(&a.1, &b.1));
    let mut validation_files = Vec::with_capacity(new_entries.len());
    let mut response_items = Vec::with_capacity(new_entries.len());
    let mut all_texts = Vec::with_capacity(new_entries.len());
    for (name, path, text, inside_root) in new_entries {
        if inside_root {
            let hash = hash_of(text.as_bytes());
            response_items.push(build_file_list_entry(kind, &name, text.clone(), &hash, false));
        }
        all_texts.push(text.clone());
        validation_files.push((name, path, text));
    }
    PreparedChanges { validation_files, response_items, replaced_names, replaced_previous_texts, mutations, all_texts }
}

async fn backup_mutations(ctx: &ConfigFilesContext, mutations: &[FileMutation]) -> Result<(), String> {
    for mutation in mutations {
        let path = match mutation {
            FileMutation::Create { .. } => continue,
            FileMutation::Save { write_path, text, previous_bytes, .. } => {
                if text.as_bytes() == previous_bytes.as_slice() {
                    continue;
                }
                write_path
            }
            FileMutation::Rename { from_path, .. } => from_path,
            FileMutation::Delete { path, .. } => path,
        };
        crate::config_loader::backup_config_text_file(path, &ctx.backup_dir).await.map_err(|err| err.to_string())?;
    }
    Ok(())
}

/// Why a change stopped. An editor on the server does not know the file locks, so a file can change until the end.
#[derive(Debug)]
enum ApplyError {
    ChangedElsewhere(String),
    Failed(String),
    /// A file could not get its name back, the message says where its content is.
    NotRestored(String),
}

impl ApplyError {
    fn message(&self) -> &str {
        match self {
            Self::ChangedElsewhere(message) | Self::Failed(message) | Self::NotRestored(message) => message,
        }
    }
}

impl From<std::io::Error> for ApplyError {
    fn from(err: std::io::Error) -> Self { Self::Failed(err.to_string()) }
}

/// A checked file that is gone was removed by someone else.
fn access_error(err: std::io::Error, path: &std::path::Path) -> ApplyError {
    if err.kind() == std::io::ErrorKind::NotFound {
        changed_elsewhere(path)
    } else {
        err.into()
    }
}

fn changed_elsewhere(path: &std::path::Path) -> ApplyError {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    ApplyError::ChangedElsewhere(format!("file '{name}' was changed by someone else in the meantime"))
}

/// A name in the same directory that the configuration loader ignores.
fn hidden_sibling(path: &std::path::Path) -> PathBuf { path.with_file_name(format!(".{:016x}.tmp", fastrand::u64(..))) }

async fn blocking_io<T: Send + 'static>(
    task: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    tokio::task::spawn_blocking(task).await.unwrap_or_else(|err| Err(std::io::Error::other(err)))
}

/// Gives a file its new name, but never replaces another file. `from` is one of the hidden names, or both names were
/// already renamed in one step.
async fn move_to_free_name(from: &std::path::Path, to: &std::path::Path) -> Result<(), ApplyError> {
    let paths = (from.to_path_buf(), to.to_path_buf());
    match blocking_io(move || move_file_to_free_name(&paths.0, &paths.1)).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Err(changed_elsewhere(to)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(changed_elsewhere(from)),
        // Some file systems can neither refuse a taken name nor link, an empty file reserves the name there.
        Err(_) => reserve_and_rename(from, to).await,
    }
}

async fn exchange(first: &std::path::Path, second: &std::path::Path) -> std::io::Result<bool> {
    let paths = (first.to_path_buf(), second.to_path_buf());
    blocking_io(move || exchange_files(&paths.0, &paths.1)).await
}

async fn reserve_and_rename(from: &std::path::Path, to: &std::path::Path) -> Result<(), ApplyError> {
    match tokio::fs::OpenOptions::new().write(true).create_new(true).open(to).await {
        Ok(placeholder) => drop(placeholder.into_std().await),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => return Err(changed_elsewhere(to)),
        Err(err) => return Err(err.into()),
    }
    if let Err(err) = tokio::fs::rename(from, to).await {
        let _ = tokio::fs::remove_file(to).await;
        return Err(err.into());
    }
    Ok(())
}

/// Takes a file out of the configuration, but only with the content that was checked.
async fn set_aside(path: &std::path::Path, checked: &[u8]) -> Result<PathBuf, ApplyError> {
    let aside = hidden_sibling(path);
    tokio::fs::rename(path, &aside).await.map_err(|err| access_error(err, path))?;
    let err = match tokio::fs::read(&aside).await {
        Ok(bytes) if bytes == checked => return Ok(aside),
        Ok(_) => changed_elsewhere(path),
        Err(err) => err.into(),
    };
    Err(put_back(&aside, path, err).await)
}

/// Returns `reason`, or that the file could not get its name back.
async fn put_back(aside: &std::path::Path, path: &std::path::Path, reason: ApplyError) -> ApplyError {
    match move_to_free_name(aside, path).await {
        Ok(()) => reason,
        Err(err) => not_restored(aside, path, err.message()),
    }
}

fn not_restored(aside: &std::path::Path, path: &std::path::Path, reason: &str) -> ApplyError {
    error!("Failed to put '{}' back, its content is in '{}': {reason}", path.display(), aside.display());
    let name = |path: &std::path::Path| path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    ApplyError::NotRestored(format!("file '{}' could not be put back, its content is in '{}'", name(path), name(aside)))
}

async fn write_text(path: &std::path::Path, text: &str) -> Result<(), ApplyError> {
    let default_name = path.file_name().and_then(|name| name.to_str()).unwrap_or("config.yml");
    crate::config_loader::write_config_text_file_without_backup(&path.to_string_lossy(), text, default_name)
        .await
        .map(|_| ())
        .map_err(|err| ApplyError::Failed(err.to_string()))
}

/// `false` when there was nothing to do.
async fn apply_mutation(mutation: &FileMutation) -> Result<bool, ApplyError> {
    match mutation {
        FileMutation::Create { path, text } => {
            let draft = hidden_sibling(path);
            write_text(&draft, text).await?;
            if let Err(err) = move_to_free_name(&draft, path).await {
                let _ = tokio::fs::remove_file(&draft).await;
                return Err(err);
            }
        }
        FileMutation::Save { write_path, text, previous_bytes, .. } => {
            if text.as_bytes() == previous_bytes.as_slice() {
                let current = tokio::fs::read(write_path).await.map_err(|err| access_error(err, write_path))?;
                return if current == *previous_bytes { Ok(false) } else { Err(changed_elsewhere(write_path)) };
            }
            replace_checked(write_path, previous_bytes, text.as_bytes(), file_mode(write_path).await).await?;
        }
        FileMutation::Rename { from_path, to_path, bytes } => move_checked(from_path, to_path, bytes).await?,
        FileMutation::Delete { path, previous_bytes, .. } => remove_checked(path, previous_bytes).await?,
    }
    Ok(true)
}

/// Like the change itself, the way back leaves a file alone that someone else edited meanwhile.
async fn undo_mutation(mutation: &FileMutation) -> Result<(), ApplyError> {
    match mutation {
        FileMutation::Create { path, text } => remove_checked(path, text.as_bytes()).await,
        FileMutation::Save { write_path, text, previous_bytes, previous_mode } => {
            replace_checked(write_path, text.as_bytes(), previous_bytes, *previous_mode).await
        }
        FileMutation::Rename { from_path, to_path, bytes } => move_checked(to_path, from_path, bytes).await,
        FileMutation::Delete { path, previous_bytes, previous_mode } => {
            restore_to_free_name(path, previous_bytes, *previous_mode).await
        }
    }
}

/// The file has one of the two names all the time where the file system can rename in one step.
async fn move_checked(from: &std::path::Path, to: &std::path::Path, checked: &[u8]) -> Result<(), ApplyError> {
    let paths = (from.to_path_buf(), to.to_path_buf());
    match blocking_io(move || rename_to_free_name(&paths.0, &paths.1)).await {
        Ok(true) => {}
        Ok(false) => return move_by_hidden_name(from, to, checked).await,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => return Err(changed_elsewhere(to)),
        Err(err) => return Err(access_error(err, from)),
    }
    let err = match tokio::fs::read(to).await {
        Ok(bytes) if bytes == checked => return Ok(()),
        Ok(_) => changed_elsewhere(from),
        Err(err) => err.into(),
    };
    Err(put_back(to, from, err).await)
}

/// For file systems that cannot refuse a taken name: only a hidden name is ever removed.
async fn move_by_hidden_name(from: &std::path::Path, to: &std::path::Path, checked: &[u8]) -> Result<(), ApplyError> {
    let aside = set_aside(from, checked).await?;
    match move_to_free_name(&aside, to).await {
        Ok(()) => Ok(()),
        Err(err) => Err(put_back(&aside, from, err).await),
    }
}

async fn remove_checked(path: &std::path::Path, checked: &[u8]) -> Result<(), ApplyError> {
    let aside = set_aside(path, checked).await?;
    match tokio::fs::remove_file(&aside).await {
        Ok(()) => Ok(()),
        Err(err) => Err(put_back(&aside, path, err.into()).await),
    }
}

/// The new text gets the name of the old one in one step, then the old one is checked.
async fn replace_checked(
    path: &std::path::Path,
    checked: &[u8],
    bytes: &[u8],
    mode: Option<u32>,
) -> Result<(), ApplyError> {
    let draft = hidden_sibling(path);
    let replaced = match restore_previous_file(&draft, bytes, mode).await {
        Ok(()) => match exchange(&draft, path).await {
            Ok(true) => return settle_exchange(&draft, path, checked, bytes).await,
            Ok(false) => swap_in(&draft, path, checked).await,
            Err(err) => Err(access_error(err, path)),
        },
        Err(err) => Err(err.into()),
    };
    if replaced.is_err() {
        let _ = tokio::fs::remove_file(&draft).await;
    }
    replaced
}

/// `displaced` holds what had the name before. An edit in there gets the name back.
async fn settle_exchange(
    displaced: &std::path::Path,
    path: &std::path::Path,
    checked: &[u8],
    bytes: &[u8],
) -> Result<(), ApplyError> {
    let result = match tokio::fs::read(displaced).await {
        Ok(found) if found == checked => Ok(()),
        found => {
            match exchange(displaced, path).await {
                Ok(true) => {}
                Ok(false) => return Err(not_restored(displaced, path, "names cannot be swapped")),
                Err(err) => return Err(not_restored(displaced, path, &err.to_string())),
            }
            // Only the own text may go, a second edit can have replaced it.
            if !tokio::fs::read(displaced).await.is_ok_and(|own| own == bytes) {
                return Err(not_restored(displaced, path, "it was changed again"));
            }
            Err(found.map_or_else(ApplyError::from, |_| changed_elsewhere(path)))
        }
    };
    if let Err(err) = tokio::fs::remove_file(displaced).await {
        error!("Failed to remove '{}': {err}", displaced.display());
    }
    result
}

/// For file systems that cannot swap two names: the name is free for a moment.
async fn swap_in(draft: &std::path::Path, path: &std::path::Path, checked: &[u8]) -> Result<(), ApplyError> {
    let aside = set_aside(path, checked).await?;
    if let Err(err) = move_to_free_name(draft, path).await {
        return Err(put_back(&aside, path, err).await);
    }
    if let Err(err) = tokio::fs::remove_file(&aside).await {
        error!("Failed to remove '{}': {err}", aside.display());
    }
    Ok(())
}

async fn restore_to_free_name(path: &std::path::Path, bytes: &[u8], mode: Option<u32>) -> Result<(), ApplyError> {
    let draft = hidden_sibling(path);
    let restored = match restore_previous_file(&draft, bytes, mode).await {
        Ok(()) => move_to_free_name(&draft, path).await,
        Err(err) => Err(err.into()),
    };
    if restored.is_err() {
        let _ = tokio::fs::remove_file(&draft).await;
    }
    restored
}

/// New files first and deletions last, so an interruption keeps as much as possible. Returns what was applied.
async fn apply_mutations(mutations: &[FileMutation]) -> (Vec<&FileMutation>, Result<(), ApplyError>) {
    let order = |mutation: &&FileMutation| match mutation {
        FileMutation::Create { .. } => 0,
        FileMutation::Save { .. } => 1,
        FileMutation::Rename { .. } => 2,
        FileMutation::Delete { .. } => 3,
    };
    let mut ordered: Vec<&FileMutation> = mutations.iter().collect();
    ordered.sort_by_key(order);
    let mut applied = Vec::new();
    for mutation in ordered {
        match apply_mutation(mutation).await {
            Ok(true) => applied.push(mutation),
            Ok(false) => {}
            Err(err) => return (applied, Err(err)),
        }
    }
    (applied, Ok(()))
}

/// A deleted file and the old name of a renamed file lose their marker. A removal itself is not recorded as an
/// own write: the watcher then reloads once more, which also covers a file that came back meanwhile.
async fn mark_template_writes(app_state: &AppState, mutations: &[FileMutation]) {
    for mutation in mutations {
        match mutation {
            FileMutation::Create { path, text } => {
                app_state.app_config.file_locks.mark_internal_write_content(path, text.as_bytes()).await;
            }
            FileMutation::Save { write_path, text, .. } => {
                app_state.app_config.file_locks.mark_internal_write_content(write_path, text.as_bytes()).await;
            }
            FileMutation::Rename { from_path, to_path, bytes, .. } => {
                let locks = &app_state.app_config.file_locks;
                locks.forget_internal_write_revision(from_path).await;
                locks.mark_internal_write_content(to_path, bytes).await;
            }
            FileMutation::Delete { path, .. } => {
                app_state.app_config.file_locks.forget_internal_write_revision(path).await;
            }
        }
    }
}

async fn undo_mutations(kind: ConfigFileKind, app_state: &AppState, applied: &[&FileMutation]) -> bool {
    let mut undo_ok = true;
    for mutation in applied.iter().rev() {
        let path = match mutation {
            FileMutation::Create { path, .. } | FileMutation::Delete { path, .. } => path,
            FileMutation::Save { write_path, .. } => write_path,
            FileMutation::Rename { from_path, .. } => from_path,
        };
        if let Err(err) = undo_mutation(mutation).await {
            error!("Failed to undo the change of {} file '{}': {}", kind.label(), path.display(), err.message());
            undo_ok = false;
            continue;
        }
        let restored = match mutation {
            FileMutation::Create { .. } => continue,
            FileMutation::Save { previous_bytes, .. } | FileMutation::Delete { previous_bytes, .. } => previous_bytes,
            FileMutation::Rename { bytes, .. } => bytes,
        };
        if kind == ConfigFileKind::Template {
            app_state.app_config.file_locks.mark_internal_write_content(path, restored).await;
        }
    }
    undo_ok
}

/// Whether the files are as they were before, and the text of the answer.
async fn undo_and_reload(
    kind: ConfigFileKind,
    app_state: &Arc<AppState>,
    applied: &[&FileMutation],
    redaction_texts: &[String],
    single_save_name: Option<&str>,
) -> (bool, String) {
    if applied.is_empty() {
        let answer = match single_save_name {
            Some(name) => format!("{} file '{name}' could not be saved; no files were modified", kind.title()),
            None => format!("{} changes failed; no files were modified", kind.title()),
        };
        return (true, answer);
    }
    if !undo_mutations(kind, app_state, applied).await {
        let answer = match single_save_name {
            Some(name) => format!(
                "{} file '{name}' could not be loaded and the previous file could not be written back",
                kind.title()
            ),
            None => format!("{} changes failed and rolling back the files failed", kind.title()),
        };
        return (false, answer);
    }
    let answer = match load_kind(kind, app_state, false).await {
        Err(reload_err) => {
            let message = redact_env_values(&reload_err.to_string(), redaction_texts);
            error!("Failed to reload restored {} files: {message}", kind.label());
            match single_save_name {
                Some(name) => format!(
                    "{} file '{name}' could not be loaded; the previous file was written back, but reloading it failed",
                    kind.title()
                ),
                None => format!(
                    "{} changes failed; the previous files were restored, but reloading them failed",
                    kind.title()
                ),
            }
        }
        Ok(()) => match single_save_name {
            Some(name) => format!("{} file '{name}' could not be loaded, the previous file was restored", kind.title()),
            None => format!("{} changes failed, the previous files were restored", kind.title()),
        },
    };
    (true, answer)
}

async fn apply_error_response(
    kind: ConfigFileKind,
    app_state: &Arc<AppState>,
    err: &ApplyError,
    applied: &[&FileMutation],
    redaction_texts: &[String],
    single_save_name: Option<&str>,
) -> Response {
    let message = redact_env_values(err.message(), redaction_texts);
    error!("Failed to apply {} file changes: {message}", kind.label());
    let (restored, answer) = undo_and_reload(kind, app_state, applied, redaction_texts, single_save_name).await;
    match err {
        ApplyError::ChangedElsewhere(_) if restored => {
            plain_error(StatusCode::CONFLICT, format!("{answer}: {message}"))
        }
        // The other answer would say that nothing changed.
        ApplyError::NotRestored(_) if restored => plain_error(StatusCode::INTERNAL_SERVER_ERROR, message),
        ApplyError::NotRestored(_) => plain_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{answer}: {message}")),
        _ => plain_error(StatusCode::INTERNAL_SERVER_ERROR, answer),
    }
}

/// Runs detached from the request: a client that disconnects must not stop the change between two files.
async fn execute_changes(
    kind: ConfigFileKind,
    app_state: &Arc<AppState>,
    changes: Vec<ConfigFileChangeDto>,
    dry_run: bool,
    single_save_name: Option<String>,
) -> Response {
    let app_state = Arc::clone(app_state);
    let task =
        tokio::spawn(
            async move { run_changes(kind, &app_state, &changes, dry_run, single_save_name.as_deref()).await },
        );
    match task.await {
        Ok(response) => response,
        Err(err) => {
            error!("The change of {} files ended unexpectedly: {err}", kind.label());
            internal_server_error!()
        }
    }
}

async fn run_changes(
    kind: ConfigFileKind,
    app_state: &Arc<AppState>,
    changes: &[ConfigFileChangeDto],
    dry_run: bool,
    single_save_name: Option<&str>,
) -> Response {
    if let Err(response) = validate_change_requests(kind, changes) {
        return *response;
    }
    let _save_lock = app_state.app_config.file_locks.write_lock_str(CONFIG_SOURCES_SAVE_LOCK).await;
    let ctx = config_files_context(app_state);
    let (entries, ops, root) = match resolve_change_plan(kind, &ctx, changes).await {
        Ok(plan) => plan,
        Err(response) => return *response,
    };
    let _file_locks = acquire_write_locks(app_state, &ops).await;
    let entry_bytes = match read_entry_bytes(kind, &entries).await {
        Ok(bytes) => bytes,
        Err(response) => return *response,
    };
    let prepared = match prepare_changes(kind, &entries, entry_bytes, &root, &ops).await {
        Ok(prepared) => prepared,
        Err(response) => return *response,
    };
    let hdhr = app_state.app_config.config.load().get_hdhr_device_overview();
    let live_ids = match kind {
        ConfigFileKind::Mapping => live_mapping_ids(app_state),
        ConfigFileKind::Template => Vec::new(),
    };
    let stored_users = match stored_users_for_validation(kind, app_state, &ctx).await {
        Ok(users) => users,
        Err(response) => return *response,
    };
    if let Err(response) = run_validation(ValidationRequest {
        kind,
        ctx: &ctx,
        files: prepared.validation_files,
        replaced_names: prepared.replaced_names,
        replaced_previous_texts: prepared.replaced_previous_texts.clone(),
        hdhr,
        live_ids,
        stored_users,
    })
    .await
    {
        return *response;
    }
    if dry_run {
        return Json(prepared.response_items).into_response();
    }

    let mut redaction_extra = prepared.all_texts;
    redaction_extra.extend(prepared.replaced_previous_texts.into_iter().flatten());
    let redaction_texts = match collect_redaction_texts(kind, &ctx, redaction_extra).await {
        Ok(texts) => texts,
        Err(response) => return *response,
    };

    if let Err(err) = backup_mutations(&ctx, &prepared.mutations).await {
        let message = redact_env_values(&err, &redaction_texts);
        error!("Failed to back up {} files before changes: {message}", kind.label());
        return plain_error(StatusCode::INTERNAL_SERVER_ERROR, message);
    }
    let (applied, write_res) = apply_mutations(&prepared.mutations).await;
    if let Err(err) = write_res {
        return apply_error_response(kind, app_state, &err, &applied, &redaction_texts, single_save_name).await;
    }
    if let Err(err) = load_kind(kind, app_state, true).await {
        let message = redact_env_values(&err.to_string(), &redaction_texts);
        let reloads = match kind {
            ConfigFileKind::Mapping => "mappings",
            ConfigFileKind::Template => "templates",
        };
        error!("Failed to reload {reloads} after changes: {message}");
        let (_, answer) = undo_and_reload(kind, app_state, &applied, &redaction_texts, single_save_name).await;
        return plain_error(StatusCode::INTERNAL_SERVER_ERROR, answer);
    }
    if kind == ConfigFileKind::Template {
        mark_template_writes(app_state, &prepared.mutations).await;
    }
    if let Some(name) = single_save_name {
        let hash = match changes.first() {
            Some(ConfigFileChangeDto::Save { text, .. }) => hash_of(text.as_bytes()),
            _ => String::new(),
        };
        return Json(ConfigFileSavedDto { name: name.to_string(), hash }).into_response();
    }
    Json(prepared.response_items).into_response()
}

async fn apply_changes(kind: ConfigFileKind, app_state: &Arc<AppState>, dto: ConfigFileChangesDto) -> Response {
    execute_changes(kind, app_state, dto.changes, dto.dry_run, None).await
}

async fn save_file(kind: ConfigFileKind, app_state: &Arc<AppState>, name: &str, text: &str, hash: &str) -> Response {
    let changes =
        vec![ConfigFileChangeDto::Save { name: name.to_string(), text: text.to_string(), hash: hash.to_string() }];
    execute_changes(kind, app_state, changes, false, Some(name.to_string())).await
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
    let previous_text = String::from_utf8(texts.target_bytes).ok();
    if let Err(response) = run_validation(ValidationRequest {
        kind,
        ctx: &ctx,
        files: texts.files,
        replaced_names: vec![name.to_string()],
        replaced_previous_texts: vec![previous_text],
        hdhr,
        live_ids,
        stored_users,
    })
    .await
    {
        return *response;
    }
    Json(ConfigFileCheckResultDto { valid: true }).into_response()
}

pub(crate) fn register_config_files(kind: ConfigFileKind, router: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    let prefix = kind.route_prefix();
    let mut router = router
        .route(
            prefix,
            get(move |State(app_state): State<Arc<AppState>>, Query(query): Query<ConfigFileListQuery>| async move {
                list_files(kind, &app_state, query.name.as_deref()).await
            }),
        )
        .route(
            format!("{prefix}/check").as_str(),
            post(move |State(app_state): State<Arc<AppState>>, Json(dto): Json<ConfigFileCheckDto>| async move {
                check_file(kind, &app_state, &dto.name, &dto.text, dto.hash.as_deref()).await
            }),
        )
        .route(
            format!("{prefix}/changes").as_str(),
            post(move |State(app_state): State<Arc<AppState>>, Json(dto): Json<ConfigFileChangesDto>| async move {
                apply_changes(kind, &app_state, dto).await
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
        .route(
            prefix,
            get(move |State(state): State<Arc<AppState>>, Query(query): Query<ConfigFileListQuery>| async move {
                list_files(kind, &state, query.name.as_deref()).await
            }),
        )
        .layer(permission_layer!(app_state, Permission::ConfigRead));
    let mut write = Router::new().route(
        format!("{prefix}/check").as_str(),
        post(move |State(state): State<Arc<AppState>>, Json(dto): Json<ConfigFileCheckDto>| async move {
            check_file(kind, &state, &dto.name, &dto.text, dto.hash.as_deref()).await
        }),
    );
    // The answer holds the text of every file, so it also needs the read permission.
    let change = Router::new()
        .route(
            format!("{prefix}/changes").as_str(),
            post(move |State(state): State<Arc<AppState>>, Json(dto): Json<ConfigFileChangesDto>| async move {
                apply_changes(kind, &state, dto).await
            }),
        )
        .layer(permission_layer!(app_state, Permission::ConfigRead))
        .layer(permission_layer!(app_state, Permission::ConfigWrite))
        .layer(DefaultBodyLimit::max(MAX_CONFIG_FILE_BODY_BYTES));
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
    Router::new().merge(read).merge(change).merge(write)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conflict<T>(result: &Result<T, ApplyError>) -> bool { matches!(result, Err(ApplyError::ChangedElsewhere(_))) }

    fn names_in(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("read dir")
            .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn a_failed_redaction_text_task_is_an_error() {
        let task = tokio::task::spawn_blocking(|| -> Vec<String> { panic!("reading the texts failed") });
        let status = super::joined_redaction_texts(task).await.map_err(|response| response.status());
        assert_eq!(status, Err(axum::http::StatusCode::INTERNAL_SERVER_ERROR));
    }

    #[tokio::test]
    async fn an_edit_on_the_server_stops_every_kind_of_change() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (a, b) = (dir.path().join("a.yml"), dir.path().join("b.yml"));
        std::fs::write(&a, "edited").expect("write");
        std::fs::write(&b, "other").expect("write");
        let checked = b"checked".to_vec();
        let free = dir.path().join("free.yml");
        let changes = [
            FileMutation::Create { path: b.clone(), text: "new".to_string() },
            FileMutation::Save {
                write_path: a.clone(),
                text: "new".to_string(),
                previous_bytes: checked.clone(),
                previous_mode: None,
            },
            FileMutation::Save {
                write_path: a.clone(),
                text: "checked".to_string(),
                previous_bytes: checked.clone(),
                previous_mode: None,
            },
            FileMutation::Rename { from_path: a.clone(), to_path: free, bytes: checked.clone() },
            FileMutation::Rename { from_path: a.clone(), to_path: b.clone(), bytes: b"edited".to_vec() },
            FileMutation::Delete { path: a.clone(), previous_bytes: checked, previous_mode: None },
        ];
        for (index, change) in changes.iter().enumerate() {
            assert!(conflict(&apply_mutation(change).await), "change {index}");
            assert_eq!(names_in(dir.path()), ["a.yml", "b.yml"], "change {index}");
            assert_eq!(std::fs::read(&a).expect("read"), b"edited", "change {index}");
            assert_eq!(std::fs::read(&b).expect("read"), b"other", "change {index}");
        }
    }

    #[tokio::test]
    async fn a_deleted_or_renamed_template_loses_its_write_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_state = crate::api::model::create_test_app_state(tuliprox_core::model::Config::default());
        let locks = &app_state.app_config.file_locks;

        let old = dir.path().join("old.yml");
        std::fs::write(&old, "same").expect("write");
        let created = [FileMutation::Create { path: old.clone(), text: "same".to_string() }];
        mark_template_writes(&app_state, &created).await;
        assert!(locks.is_internal_write_revision(&old).await);

        std::fs::remove_file(&old).expect("remove");
        let deleted =
            [FileMutation::Delete { path: old.clone(), previous_bytes: b"same".to_vec(), previous_mode: None }];
        mark_template_writes(&app_state, &deleted).await;
        std::fs::write(&old, "same").expect("write back");
        assert!(!locks.is_internal_write_revision(&old).await, "a deleted file keeps no marker");

        let from = dir.path().join("from.yml");
        let to = dir.path().join("to.yml");
        std::fs::write(&from, "same").expect("write");
        let created = [FileMutation::Create { path: from.clone(), text: "same".to_string() }];
        mark_template_writes(&app_state, &created).await;
        std::fs::rename(&from, &to).expect("rename");
        let renamed = [FileMutation::Rename { from_path: from.clone(), to_path: to.clone(), bytes: b"same".to_vec() }];
        mark_template_writes(&app_state, &renamed).await;
        assert!(locks.is_internal_write_revision(&to).await, "the new name carries the marker");
        std::fs::write(&from, "same").expect("write back");
        assert!(!locks.is_internal_write_revision(&from).await, "the old name keeps no marker");
    }

    #[tokio::test]
    async fn a_file_that_is_gone_counts_as_changed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("gone.yml");
        let save = FileMutation::Save {
            write_path: path.clone(),
            text: "new".to_string(),
            previous_bytes: b"checked".to_vec(),
            previous_mode: None,
        };
        let delete = FileMutation::Delete { path, previous_bytes: b"checked".to_vec(), previous_mode: None };
        assert!(conflict(&apply_mutation(&save).await));
        assert!(conflict(&apply_mutation(&delete).await));
        assert_eq!(names_in(dir.path()), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_file_that_can_not_go_back_is_reported_with_its_place() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (aside, path) = (dir.path().join(".x.tmp"), dir.path().join("a.yml"));
        std::fs::write(&aside, "a").expect("write");
        std::fs::write(&path, "new").expect("write");
        let err = put_back(&aside, &path, changed_elsewhere(&path)).await;
        assert!(matches!(err, ApplyError::NotRestored(_)));
        assert!(err.message().contains("a.yml") && err.message().contains(".x.tmp"), "{}", err.message());
        assert_eq!(names_in(dir.path()), [".x.tmp", "a.yml"]);
    }

    #[tokio::test]
    async fn a_conflict_undoes_the_changes_before_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_state = crate::api::model::create_test_app_state(tuliprox_core::model::Config::default());
        let (a, b) = (dir.path().join("a.yml"), dir.path().join("b.yml"));
        std::fs::write(&a, "a").expect("write");
        std::fs::write(&b, "edited").expect("write");
        let mutations = [
            FileMutation::Delete { path: b.clone(), previous_bytes: b"b".to_vec(), previous_mode: None },
            FileMutation::Rename { from_path: a.clone(), to_path: dir.path().join("c.yml"), bytes: b"a".to_vec() },
            FileMutation::Create { path: dir.path().join("d.yml"), text: "d".to_string() },
        ];
        let (applied, result) = apply_mutations(&mutations).await;
        assert!(conflict(&result));
        assert_eq!(applied.len(), 2);
        let err = result.expect_err("conflict");
        let response = apply_error_response(ConfigFileKind::Mapping, &app_state, &err, &applied, &[], None).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(names_in(dir.path()), ["a.yml", "b.yml"]);
        assert_eq!(std::fs::read(&b).expect("read"), b"edited");
    }

    #[tokio::test]
    async fn the_way_back_restores_every_kind_of_change_or_leaves_a_new_edit_alone() {
        for edited in [false, true] {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = |name: &str| dir.path().join(name);
            for name in ["save", "from", "delete"] {
                std::fs::write(path(name), "old").expect("write");
            }
            let old = b"old".to_vec();
            let changes = [
                FileMutation::Create { path: path("create"), text: "new".to_string() },
                FileMutation::Save {
                    write_path: path("save"),
                    text: "new".to_string(),
                    previous_bytes: old.clone(),
                    previous_mode: None,
                },
                FileMutation::Rename { from_path: path("from"), to_path: path("to"), bytes: old.clone() },
                FileMutation::Delete { path: path("delete"), previous_bytes: old, previous_mode: None },
            ];
            let (applied, result) = apply_mutations(&changes).await;
            assert!(result.is_ok());
            assert_eq!(names_in(dir.path()), ["create", "save", "to"]);
            if edited {
                for name in ["create", "save", "to", "delete"] {
                    std::fs::write(path(name), "edited").expect("write");
                }
            }
            for change in applied {
                assert_eq!(conflict(&undo_mutation(change).await), edited);
            }
            let (names, text): (&[&str], &[u8]) = if edited {
                (&["create", "delete", "save", "to"], b"edited")
            } else {
                (&["delete", "from", "save"], b"old")
            };
            assert_eq!(names_in(dir.path()), names);
            for name in names {
                assert_eq!(std::fs::read(path(name)).expect("read"), text, "{name}");
            }
        }
    }

    #[tokio::test]
    async fn an_edit_that_was_swapped_out_gets_its_name_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (path, displaced) = (dir.path().join("a.yml"), dir.path().join("displaced"));
        let read = |path: &std::path::Path| std::fs::read(path).ok();
        let set = |own: &str| {
            std::fs::write(&path, own).expect("write");
            std::fs::write(&displaced, "edited").expect("write");
        };
        set("new");
        if !exchange(&path, &displaced).await.expect("exchange") {
            return;
        }
        set("new");
        assert!(conflict(&settle_exchange(&displaced, &path, b"old", b"new").await));
        assert_eq!((read(&path), read(&displaced)), (Some(b"edited".to_vec()), None));
        set("edited again");
        let result = settle_exchange(&displaced, &path, b"old", b"new").await;
        assert!(matches!(result, Err(ApplyError::NotRestored(_))));
        assert_eq!((read(&path), read(&displaced)), (Some(b"edited".to_vec()), Some(b"edited again".to_vec())));
    }

    #[tokio::test]
    async fn saving_works_without_swapping_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (path, draft) = (dir.path().join("a.yml"), dir.path().join("draft"));
        std::fs::write(&path, "old").expect("write");
        std::fs::write(&draft, "new").expect("write");
        assert!(conflict(&swap_in(&draft, &path, b"other").await));
        assert_eq!(std::fs::read(&path).expect("read"), b"old");
        assert!(swap_in(&draft, &path, b"old").await.is_ok());
        assert_eq!(std::fs::read(&path).expect("read"), b"new");
        assert_eq!(std::fs::read_dir(dir.path()).expect("dir").count(), 1);
    }

    #[tokio::test]
    async fn renaming_works_without_a_rename_that_refuses_taken_names() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).expect("dir");
        let (from, taken, free) = (dir.path().join("a.yml"), sub.join("b.yml"), sub.join("c.yml"));
        std::fs::write(&from, "a").expect("write");
        std::fs::write(&taken, "b").expect("write");
        assert!(conflict(&move_by_hidden_name(&from, &free, b"other").await));
        assert!(conflict(&move_by_hidden_name(&from, &taken, b"a").await));
        assert_eq!(names_in(dir.path()), ["a.yml", "sub"]);
        assert_eq!(names_in(&sub), ["b.yml"]);
        assert_eq!(std::fs::read(&from).expect("read"), b"a");
        assert_eq!(std::fs::read(&taken).expect("read"), b"b");
        assert!(move_by_hidden_name(&from, &free, b"a").await.is_ok());
        assert_eq!(names_in(dir.path()), ["sub"]);
        assert_eq!(names_in(&sub), ["b.yml", "c.yml"]);
        assert_eq!(std::fs::read(&free).expect("read"), b"a");
    }

    #[tokio::test]
    async fn a_file_that_appears_while_saving_is_never_replaced() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("a.yml");
        std::fs::write(&path, "old").expect("write");
        let aside = set_aside(&path, b"old").await.expect("aside");
        std::fs::write(&path, "edited").expect("write");
        let draft = dir.path().join("draft");
        std::fs::write(&draft, "new").expect("write");
        assert!(conflict(&move_to_free_name(&draft, &path).await));
        let kept = put_back(&aside, &path, changed_elsewhere(&path)).await;
        assert!(matches!(kept, ApplyError::NotRestored(_)));
        assert_eq!(std::fs::read(&path).expect("read"), b"edited");
        assert_eq!(std::fs::read(&aside).expect("read"), b"old");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_save_keeps_the_mode_and_leaves_no_other_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("a.yml");
        std::fs::write(&path, "old").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).expect("mode");
        let mode = file_mode(&path).await;
        let save = |checked: &[u8]| FileMutation::Save {
            write_path: path.clone(),
            text: "new".to_string(),
            previous_bytes: checked.to_vec(),
            previous_mode: mode,
        };
        assert!(conflict(&apply_mutation(&save(b"other")).await));
        assert_eq!(std::fs::read(&path).expect("read"), b"old");
        assert!(matches!(apply_mutation(&save(b"old")).await, Ok(true)));
        assert_eq!(std::fs::read(&path).expect("read"), b"new");
        assert_eq!(std::fs::metadata(&path).expect("metadata").permissions().mode() & 0o777, 0o640);
        assert_eq!(std::fs::read_dir(dir.path()).expect("dir").count(), 1);
    }

    #[tokio::test]
    async fn a_reserved_name_is_never_replaced() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (from, taken, free) = (dir.path().join("a"), dir.path().join("b"), dir.path().join("c"));
        std::fs::write(&from, "a").expect("write");
        std::fs::write(&taken, "b").expect("write");
        assert!(conflict(&reserve_and_rename(&from, &taken).await));
        assert_eq!(std::fs::read(&taken).expect("read"), b"b");
        assert!(reserve_and_rename(&from, &free).await.is_ok());
        assert_eq!(names_in(dir.path()), ["b", "c"]);
        assert_eq!(std::fs::read(&free).expect("read"), b"a");
    }

    #[test]
    fn new_names_are_ones_that_the_loader_finds_and_a_backup_can_hold() {
        assert!(is_well_formed_new_name("sub/a.yml"));
        for name in ["archive~/a.yml", "archive.swp/a.yml", "archive.SWP/a.yml", ".git/a.yml", "a.txt"] {
            assert!(!is_well_formed_new_name(name), "{name}");
        }
        let longest = "a".repeat(MAX_CONFIG_FILE_BASE_NAME_BYTES - 4);
        assert!(is_well_formed_new_name(&format!("sub/{longest}.yml")));
        assert!(!is_well_formed_new_name(&format!("sub/{longest}a.yml")));
    }

    #[tokio::test]
    async fn the_longest_new_name_can_be_backed_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join(format!("{}.yml", "a".repeat(MAX_CONFIG_FILE_BASE_NAME_BYTES - 4)));
        std::fs::write(&file, "a").expect("write");
        let backup =
            crate::config_loader::backup_config_text_file(&file, &dir.path().join("backup").to_string_lossy()).await;
        assert!(backup.is_ok(), "{:?}", backup.err());
    }
}
