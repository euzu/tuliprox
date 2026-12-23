use crate::api::{
    api_utils::internal_server_error,
    auth_middleware::permission_layer,
    config_file::{ConfigFile, CONFIG_SOURCES_SAVE_LOCK},
    endpoints::v1_api_config::file_revision_from_bytes as hash_of,
    model::AppState,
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
    foundation::{MapperParsePosition, MapperScript},
    model::{
        permission::Permission, HdHomeRunDeviceOverview, MappingFileCheckDto, MappingFileCheckResultDto,
        MappingFileDto, MappingFileErrorDto, MappingFileSaveDto, MappingFileSavedDto, MappingsDto, PatternTemplate,
        Prepare, SourcesConfigDto,
    },
    utils::CONSTANTS,
};
use std::{
    collections::{HashMap, HashSet},
    path::{Component, PathBuf},
    sync::Arc,
};
use tuliprox_core::model::CompiledMappings;

/// Largest accepted mapping file text, in bytes.
const MAX_MAPPING_FILE_TEXT_BYTES: usize = 1024 * 1024;
/// Largest accepted request body, in bytes. The JSON body carries the text
/// escaped, so it may exceed the text limit itself.
const MAX_MAPPING_FILE_BODY_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
struct MappingFileEntry {
    name: String,
    path: PathBuf,
}

/// Resolved mapping and template locations plus the backup directory,
/// copied out of the live snapshots before any lock is taken.
#[derive(Debug, Clone)]
struct MappingFilesContext {
    template_path: String,
    mapping_path: String,
    backup_dir: String,
    sources_path: String,
}

fn mapping_files_context(app_state: &AppState) -> MappingFilesContext {
    let paths = app_state.app_config.paths.load();
    let config = app_state.app_config.config.load();
    let (template_path, mapping_path) = crate::config_loader::resolve_template_and_mapping_paths(
        &paths,
        config.template_path.as_deref(),
        config.mapping_path.as_deref(),
    );
    MappingFilesContext {
        template_path,
        mapping_path,
        backup_dir: config.get_backup_dir().into_owned(),
        sources_path: paths.sources_file_path.clone(),
    }
}

fn error_response(status: StatusCode, dto: MappingFileErrorDto) -> Response { (status, Json(dto)).into_response() }

fn plain_error(status: StatusCode, error: String) -> Response {
    error_response(status, MappingFileErrorDto { error, ..Default::default() })
}

fn file_error(status: StatusCode, error: String, file: &str) -> Response {
    error_response(status, MappingFileErrorDto { error, file: Some(file.to_string()), ..Default::default() })
}

/// A client supplied name is only usable when it cannot leave the mapping
/// directory by construction: no absolute prefix, no parent or current
/// directory segment and no backslash separator.
fn is_well_formed_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('\\')
        && std::path::Path::new(name).components().all(|component| matches!(component, Component::Normal(_)))
}

/// The directory a mapping file must stay inside: the configured directory,
/// or the parent of the configured file for a single file configuration.
fn containment_root(mapping_path: &str) -> PathBuf {
    let path = PathBuf::from(mapping_path);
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

async fn list_entries(mapping_path: &str) -> Result<Vec<MappingFileEntry>, Box<Response>> {
    let path = mapping_path.to_string();
    match tokio::task::spawn_blocking(move || tuliprox_core::utils::list_mapping_files(&path)).await {
        Ok(Ok(files)) => Ok(files.into_iter().map(|(name, path)| MappingFileEntry { name, path }).collect()),
        Ok(Err(err)) => {
            error!("Failed to list mapping files: {err}");
            Err(Box::new(internal_server_error!()))
        }
        Err(err) => {
            error!("Failed to list mapping files: {err}");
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
    replacements.sort_by_key(|item| std::cmp::Reverse(item.0.len()));
    let mut redacted = message.to_string();
    for (value, placeholder) in &replacements {
        redacted = redacted.replace(value.as_str(), placeholder.as_str());
    }
    redacted
}

/// The 1-based line and column of a YAML error in `text`, when the parser
/// reports one. The position is read from the text as written, because a
/// position in the env-resolved text shifts columns behind a reference. A
/// text that only fails once resolved has no position in the written text.
fn yaml_error_position(text: &str) -> (Option<usize>, Option<usize>) {
    // A reference may stand for a number or a flag, so only the syntax of such a text can be checked.
    let checked = if CONSTANTS.re_env_var.is_match(text) {
        shared::utils::yaml_from_str::<serde_json::Value>(text).map(|_| ())
    } else {
        shared::utils::yaml_from_str::<MappingsDto>(text).map(|_| ())
    };
    match checked {
        Ok(()) => (None, None),
        Err(err) => err.location().map_or((None, None), |location| {
            (usize::try_from(location.line()).ok(), usize::try_from(location.column()).ok())
        }),
    }
}

struct MappingValidationInput {
    /// Name, path and text (with the replacement applied) of every file.
    files: Vec<(String, PathBuf, String)>,
    replaced_name: String,
    replaced_previous_text: Option<String>,
    /// Ids of the mappings compiled into the live targets. Used when the
    /// previous file cannot be parsed and its ids are otherwise unknown.
    live_mapping_ids: Vec<String>,
    template_path: String,
    sources_path: String,
    hdhr: Option<HdHomeRunDeviceOverview>,
}

struct MappingValidationError {
    message: String,
    file: Option<String>,
    line: Option<usize>,
    column: Option<usize>,
    in_script: bool,
}

fn validation_error(message: String, file: Option<String>) -> MappingValidationError {
    MappingValidationError { message, file, line: None, column: None, in_script: false }
}

/// Finds the file whose own preparation fails and, for a mapper syntax
/// error in that file, the position of the error in the script text. The
/// parsed DTOs hold env-resolved scripts, so the position is read from the
/// script as written in `raw_texts` (aligned with `parsed`): a resolved
/// reference before the error would shift its column. Without a raw script
/// that fails the same way, no position is reported.
fn attribute_prepare_error(
    parsed: &[(String, PathBuf, MappingsDto)],
    prepared_templates: Option<&[PatternTemplate]>,
    raw_texts: &[String],
) -> (Option<String>, Option<usize>, Option<usize>) {
    for (index, (name, _, dto)) in parsed.iter().enumerate() {
        let mut candidate = dto.clone();
        if candidate.mappings.prepare(prepared_templates).is_err() {
            let raw_dto =
                raw_texts.get(index).and_then(|text| tuliprox_core::utils::parse_mappings_text(text, false).ok());
            for (mapping_index, mapping) in dto.mappings.mapping.iter().enumerate() {
                let raw_mappers = raw_dto
                    .as_ref()
                    .and_then(|raw| raw.mappings.mapping.get(mapping_index))
                    .and_then(|raw| raw.mapper.as_deref());
                for (mapper_index, mapper) in mapping.mapper.as_deref().unwrap_or_default().iter().enumerate() {
                    if !mapper.mapper_type.is_dsl()
                        || MapperScript::parse_detailed(&mapper.script, prepared_templates).is_ok()
                    {
                        continue;
                    }
                    let Some(raw_script) = raw_mappers.and_then(|mappers| mappers.get(mapper_index)) else {
                        continue;
                    };
                    if let Err((_, MapperParsePosition::Typed(position))) =
                        MapperScript::parse_detailed(&raw_script.script, prepared_templates)
                    {
                        return (Some(name.clone()), Some(position.line), Some(position.column));
                    }
                }
            }
            return (Some(name.clone()), None, None);
        }
    }
    (None, None, None)
}

fn mapping_id_in_message(message: &str) -> Option<String> {
    let start = message.find("Mapping '")? + "Mapping '".len();
    let rest = &message[start..];
    let end = rest.find('\'')?;
    Some(rest[..end].to_string())
}

/// Validates the complete mapping set held in `input`, in memory, with the
/// preparation of the normal config load: YAML parse, template merge and
/// preparation, sources preparation, mapping merge (stage conflicts),
/// filter and mapper preparation, Rhai compilation, and the check that no
/// mapping removed by the replacement is still used by a target.
fn validate_mapping_set(input: &MappingValidationInput) -> Result<(), MappingValidationError> {
    let mut parsed: Vec<(String, PathBuf, MappingsDto)> = Vec::with_capacity(input.files.len());
    for (name, path, text) in &input.files {
        match tuliprox_core::utils::parse_mappings_text(text, true) {
            Ok(dto) => parsed.push((name.clone(), path.clone(), dto)),
            Err(err) => {
                let (line, column) = yaml_error_position(text);
                // The parser quotes the text around an error. Only the edited text may come back.
                let message = if name == &input.replaced_name {
                    err.to_string()
                } else {
                    format!("Mapping file '{name}' can't be read, correct it first")
                };
                return Err(MappingValidationError {
                    message,
                    file: Some(name.clone()),
                    line,
                    column,
                    in_script: false,
                });
            }
        }
    }

    let mut sources_dto = read_sources_dto(input)?;
    let target_usage = target_mapping_usage(sources_dto.as_ref());
    let sources_inline = sources_dto.as_ref().and_then(|dto| dto.templates.clone());
    let mut mapping_inline: Vec<PatternTemplate> = Vec::new();
    for (_, _, dto) in &parsed {
        if let Some(templates) = &dto.mappings.templates {
            mapping_inline.extend(templates.iter().cloned());
        }
    }
    // The parser quotes the text around an error, so a broken template file gets a message of its own.
    tuliprox_core::utils::read_templates_file(&input.template_path, true)
        .map_err(|_| validation_error("The template file can't be read, correct it first".to_string(), None))?;
    let bundle = crate::config_loader::read_templates(
        Some(input.template_path.as_str()),
        true,
        sources_inline.as_deref(),
        Some(mapping_inline.as_slice()),
    )
    .map_err(|err| validation_error(err.to_string(), None))?;
    let prepared_templates = bundle.prepared;
    if let Some(dto) = sources_dto.as_mut() {
        dto.prepare(true, input.hdhr.as_ref(), prepared_templates.as_deref())
            .map_err(|_| validation_error("source.yml has an invalid entry, correct it first".to_string(), None))?;
    }

    let merge_input: Vec<(PathBuf, MappingsDto)> =
        parsed.iter().map(|(_, path, dto)| (path.clone(), dto.clone())).collect();
    let merged = tuliprox_core::utils::merge_mapping_definitions(merge_input).map_err(|err| {
        let message = err.to_string();
        let file = input
            .files
            .iter()
            .filter_map(|(name, path, _)| message.rfind(&path.display().to_string()).map(|pos| (pos, name.clone())))
            .max_by_key(|(pos, _)| *pos)
            .map(|(_, name)| name);
        validation_error(message, file)
    })?;

    let mut prepared_merged = merged.clone();
    if let Err(err) = prepared_merged.mappings.prepare(prepared_templates.as_deref()) {
        let raw_texts: Vec<String> = input.files.iter().map(|(_, _, text)| text.clone()).collect();
        let (file, line, column) = attribute_prepare_error(&parsed, prepared_templates.as_deref(), &raw_texts);
        return Err(MappingValidationError { message: err.to_string(), file, line, column, in_script: line.is_some() });
    }
    CompiledMappings::try_from(&prepared_merged).map_err(|err| {
        let message = err.to_string();
        let file = mapping_id_in_message(&message).and_then(|id| {
            parsed
                .iter()
                .find(|(_, _, dto)| dto.mappings.mapping.iter().any(|mapping| mapping.id == id))
                .map(|(name, _, _)| name.clone())
        });
        validation_error(message, file)
    })?;

    check_removed_ids(input, &parsed, &merged, &target_usage)
}

/// The sources DTO of the file on disk, env-resolved and unprepared, for
/// its inline templates and its target mapping references. The normal load
/// needs a readable sources file, so the validation does too.
fn read_sources_dto(input: &MappingValidationInput) -> Result<Option<SourcesConfigDto>, MappingValidationError> {
    if input.sources_path.is_empty() {
        return Ok(None);
    }
    let unreadable = || validation_error("source.yml can't be read, correct it first".to_string(), None);
    let text = std::fs::read_to_string(&input.sources_path).map_err(|_| unreadable())?;
    let resolved = tuliprox_core::utils::resolve_env_var(&text);
    shared::utils::yaml_from_str::<SourcesConfigDto>(&resolved)
        .map(Some)
        // The parser quotes the text around an error, which can hold provider credentials.
        .map_err(|_| unreadable())
}

/// Mapping id to the names of the targets that use it, in source order.
fn target_mapping_usage(sources_dto: Option<&SourcesConfigDto>) -> HashMap<String, Vec<String>> {
    let mut usage: HashMap<String, Vec<String>> = HashMap::new();
    let Some(dto) = sources_dto else {
        return usage;
    };
    for source in &dto.sources {
        for target in &source.targets {
            for id in target.mapping.as_deref().unwrap_or_default() {
                let names = usage.entry(id.clone()).or_default();
                if !names.contains(&target.name) {
                    names.push(target.name.clone());
                }
            }
        }
    }
    usage
}

/// Refuses a replacement that drops a mapping id a target still uses.
fn check_removed_ids(
    input: &MappingValidationInput,
    parsed: &[(String, PathBuf, MappingsDto)],
    merged: &MappingsDto,
    target_usage: &HashMap<String, Vec<String>>,
) -> Result<(), MappingValidationError> {
    let new_ids: HashSet<&str> = merged.mappings.mapping.iter().map(|mapping| mapping.id.as_str()).collect();
    let mut old_ids: HashSet<String> = HashSet::new();
    for (name, _, dto) in parsed {
        if name == &input.replaced_name {
            continue;
        }
        old_ids.extend(dto.mappings.mapping.iter().map(|mapping| mapping.id.clone()));
    }
    match input
        .replaced_previous_text
        .as_deref()
        .and_then(|previous| tuliprox_core::utils::parse_mappings_text(previous, true).ok())
    {
        Some(dto) => old_ids.extend(dto.mappings.mapping.iter().map(|mapping| mapping.id.clone())),
        // The previous file cannot be parsed, so its ids are known only from the live mappings.
        // Without them a repair could drop a mapping that a target still uses.
        None => old_ids.extend(input.live_mapping_ids.iter().cloned()),
    }
    let mut removed: Vec<&String> = old_ids.iter().filter(|id| !new_ids.contains(id.as_str())).collect();
    removed.sort();
    for id in removed {
        if let Some(targets) = target_usage.get(id) {
            return Err(validation_error(
                format!("mapping '{id}' is used by target(s) {} and was removed", targets.join(", ")),
                Some(input.replaced_name.clone()),
            ));
        }
    }
    Ok(())
}

/// Texts of the source file and the template files, whose resolved values can show up in an error.
pub(crate) fn related_texts(sources_path: &str, template_path: &str) -> Vec<String> {
    let templates = tuliprox_core::utils::list_mapping_files(template_path).unwrap_or_default();
    std::iter::once(PathBuf::from(sources_path))
        .chain(templates.into_iter().map(|(_, path)| path))
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .collect()
}

struct ReadTexts {
    /// Name, path and text of every file, with the new text in place of the
    /// replaced file. Other files are served exactly as read from disk.
    files: Vec<(String, PathBuf, String)>,
    /// The replaced file as it is on disk, for the hash check and rollback.
    target_bytes: Vec<u8>,
}

async fn resolve_entry(
    ctx: &MappingFilesContext,
    name: &str,
) -> Result<(MappingFileEntry, Vec<MappingFileEntry>), Box<Response>> {
    if !is_well_formed_name(name) {
        return Err(Box::new(file_error(StatusCode::BAD_REQUEST, format!("invalid mapping file name '{name}'"), name)));
    }
    let entries = list_entries(&ctx.mapping_path).await?;
    let Some(mut entry) = entries.iter().find(|candidate| candidate.name == name).cloned() else {
        return Err(Box::new(file_error(StatusCode::NOT_FOUND, format!("unknown mapping file '{name}'"), name)));
    };
    let root = containment_root(&ctx.mapping_path);
    if !resolves_inside(&entry.path, &root) {
        return Err(Box::new(file_error(
            StatusCode::BAD_REQUEST,
            format!("mapping file '{name}' resolves outside the mapping directory"),
            name,
        )));
    }
    // Write through a link inside the directory instead of replacing it with a file.
    if let Ok(resolved) = std::fs::canonicalize(&entry.path) {
        entry.path = resolved;
    }
    Ok((entry, entries))
}

/// Reads every mapping file with `new_text` in place of `replaced`. A second
/// name that links to the replaced file gets the new text too.
async fn read_texts(
    entries: &[MappingFileEntry],
    replaced: &MappingFileEntry,
    new_text: &str,
) -> Result<ReadTexts, Box<Response>> {
    let mut files = Vec::with_capacity(entries.len());
    let mut target_bytes = Vec::new();
    for entry in entries {
        let bytes = match tokio::fs::read(&entry.path).await {
            Ok(bytes) => bytes,
            Err(err) => {
                error!("Failed to read mapping file '{}': {err}", entry.name);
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
                        format!("mapping file '{}' is not valid UTF-8", entry.name),
                        &entry.name,
                    )));
                }
            }
        }
    }
    Ok(ReadTexts { files, target_bytes })
}

/// The ids of the mappings compiled into the live targets, without duplicates.
fn live_mapping_ids(app_state: &AppState) -> Vec<String> {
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

async fn run_validation(
    ctx: &MappingFilesContext,
    texts: ReadTexts,
    replaced_name: &str,
    hdhr: Option<HdHomeRunDeviceOverview>,
    live_mapping_ids: Vec<String>,
) -> Result<(), Box<Response>> {
    let input = MappingValidationInput {
        files: texts.files,
        replaced_name: replaced_name.to_string(),
        replaced_previous_text: String::from_utf8(texts.target_bytes).ok(),
        live_mapping_ids,
        template_path: ctx.template_path.clone(),
        sources_path: ctx.sources_path.clone(),
        hdhr,
    };
    let validation = tokio::task::spawn_blocking(move || {
        validate_mapping_set(&input).map_err(|mut err| {
            let mut texts = related_texts(&input.sources_path, &input.template_path);
            texts.extend(input.replaced_previous_text);
            texts.extend(input.files.into_iter().map(|(_, _, text)| text));
            err.message = redact_env_values(&err.message, &texts);
            err
        })
    });
    match validation.await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(Box::new(error_response(
            StatusCode::BAD_REQUEST,
            MappingFileErrorDto {
                error: err.message,
                file: err.file,
                line: err.line,
                column: err.column,
                in_script: err.in_script,
                hash: None,
            },
        ))),
        Err(err) => {
            error!("Mapping validation failed: {err}");
            Err(Box::new(internal_server_error!()))
        }
    }
}

fn check_text_size(text: &str) -> Result<(), Box<Response>> {
    if text.len() > MAX_MAPPING_FILE_TEXT_BYTES {
        Err(Box::new(plain_error(
            StatusCode::BAD_REQUEST,
            format!(
                "mapping file text is too large: {} bytes, at most {MAX_MAPPING_FILE_TEXT_BYTES} are allowed",
                text.len()
            ),
        )))
    } else {
        Ok(())
    }
}

fn conflict_response(name: &str, current_hash: &str) -> Response {
    error_response(
        StatusCode::CONFLICT,
        MappingFileErrorDto {
            error: format!("mapping file '{name}' changed on server; reload and retry"),
            file: Some(name.to_string()),
            line: None,
            column: None,
            in_script: false,
            hash: Some(current_hash.to_string()),
        },
    )
}

async fn list_mapping_files(State(app_state): State<Arc<AppState>>) -> Response {
    let ctx = mapping_files_context(&app_state);
    let entries = match list_entries(&ctx.mapping_path).await {
        Ok(entries) => entries,
        Err(response) => return *response,
    };
    let mut files = Vec::with_capacity(entries.len());
    let root = containment_root(&ctx.mapping_path);
    // A link that leaves the mapping directory is loaded as a mapping, but its content is not served.
    for entry in entries.iter().filter(|entry| resolves_inside(&entry.path, &root)) {
        let bytes = match tokio::fs::read(&entry.path).await {
            Ok(bytes) => bytes,
            Err(err) => {
                error!("Failed to read mapping file '{}': {err}", entry.name);
                files.push(MappingFileDto { name: entry.name.clone(), unreadable: true, ..Default::default() });
                continue;
            }
        };
        let hash = hash_of(&bytes);
        // One file that is not valid UTF-8 marks only itself unreadable; the others stay usable.
        let Ok(text) = String::from_utf8(bytes) else {
            files.push(MappingFileDto {
                name: entry.name.clone(),
                text: String::new(),
                hash,
                mapping_ids: Vec::new(),
                unreadable: true,
            });
            continue;
        };
        let mapping_ids = tuliprox_core::utils::parse_mappings_text(&text, false)
            .map(|dto| dto.mappings.mapping.iter().map(|mapping| mapping.id.clone()).collect())
            .unwrap_or_default();
        files.push(MappingFileDto { name: entry.name.clone(), text, hash, mapping_ids, unreadable: false });
    }
    Json(files).into_response()
}

/// Writes the previous file content back after a failed reload. The atomic
/// write replaces the file, so its former mode is restored on Unix.
async fn restore_previous_mapping_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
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

async fn save_mapping_file(
    State(app_state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Json(dto): Json<MappingFileSaveDto>,
) -> Response {
    if let Err(response) = check_text_size(&dto.text) {
        return *response;
    }
    let _save_lock = app_state.app_config.file_locks.write_lock_str(CONFIG_SOURCES_SAVE_LOCK).await;
    let ctx = mapping_files_context(&app_state);
    let (entry, entries) = match resolve_entry(&ctx, &name).await {
        Ok(resolved) => resolved,
        Err(response) => return *response,
    };
    let _file_lock = app_state.app_config.file_locks.write_lock(&entry.path).await;
    let texts = match read_texts(&entries, &entry, &dto.text).await {
        Ok(texts) => texts,
        Err(response) => return *response,
    };
    let current_hash = hash_of(&texts.target_bytes);
    if current_hash != dto.hash {
        return conflict_response(&name, &current_hash);
    }
    let current_bytes = texts.target_bytes.clone();
    let all_texts: Vec<String> = texts.files.iter().map(|(_, _, text)| text.clone()).collect();
    let hdhr = app_state.app_config.config.load().get_hdhr_device_overview();
    if let Err(response) = run_validation(&ctx, texts, &name, hdhr, live_mapping_ids(&app_state)).await {
        return *response;
    }

    let path_str = entry.path.to_string_lossy().into_owned();
    let default_name =
        entry.path.file_name().map_or_else(|| name.clone(), |value| value.to_string_lossy().into_owned());
    if let Err(err) =
        crate::config_loader::write_config_text_file(&path_str, &ctx.backup_dir, &dto.text, &default_name, None).await
    {
        let message = redact_env_values(&err.to_string(), &all_texts);
        error!("Failed to save mapping file '{name}': {message}");
        return plain_error(StatusCode::INTERNAL_SERVER_ERROR, message);
    }

    match ConfigFile::load_mapping(&app_state).await {
        Ok(sources_reloaded) => ConfigFile::announce_mapping_load(&app_state, sources_reloaded),
        Err(err) => {
            let mut all_texts = all_texts;
            all_texts.extend(related_texts(&ctx.sources_path, &ctx.template_path));
            all_texts.extend(String::from_utf8(current_bytes.clone()));
            let message = redact_env_values(&err.to_string(), &all_texts);
            error!("Failed to reload mappings after saving '{name}': {message}");
            let answer = match restore_previous_mapping_file(&entry.path, &current_bytes).await {
                Err(restore_err) => {
                    error!("Failed to restore mapping file '{name}': {restore_err}");
                    format!("Mapping file '{name}' could not be loaded and the previous file could not be written back")
                }
                Ok(()) => match ConfigFile::load_mapping(&app_state).await {
                    Err(reload_err) => {
                        let message = redact_env_values(&reload_err.to_string(), &all_texts);
                        error!("Failed to reload restored mapping file '{name}': {message}");
                        format!(
                            "Mapping file '{name}' could not be loaded; the previous file was written back, but reloading it failed"
                        )
                    }
                    Ok(_) => format!("Mapping file '{name}' could not be loaded, the previous file was restored"),
                },
            };
            return plain_error(StatusCode::INTERNAL_SERVER_ERROR, answer);
        }
    }
    Json(MappingFileSavedDto { name: name.clone(), hash: hash_of(dto.text.as_bytes()) }).into_response()
}

async fn check_mapping_file(State(app_state): State<Arc<AppState>>, Json(dto): Json<MappingFileCheckDto>) -> Response {
    if let Err(response) = check_text_size(&dto.text) {
        return *response;
    }
    let _save_lock = app_state.app_config.file_locks.write_lock_str(CONFIG_SOURCES_SAVE_LOCK).await;
    let ctx = mapping_files_context(&app_state);
    let (entry, entries) = match resolve_entry(&ctx, &dto.name).await {
        Ok(resolved) => resolved,
        Err(response) => return *response,
    };
    let texts = match read_texts(&entries, &entry, &dto.text).await {
        Ok(texts) => texts,
        Err(response) => return *response,
    };
    if let Some(hash) = &dto.hash {
        let current_hash = hash_of(&texts.target_bytes);
        if current_hash != *hash {
            return conflict_response(&dto.name, &current_hash);
        }
    }
    let hdhr = app_state.app_config.config.load().get_hdhr_device_overview();
    if let Err(response) = run_validation(&ctx, texts, &dto.name, hdhr, live_mapping_ids(&app_state)).await {
        return *response;
    }
    Json(MappingFileCheckResultDto { valid: true }).into_response()
}

pub fn v1_api_mapping_files_register(router: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    router
        .route("/config/mapping-files", get(list_mapping_files))
        .route("/config/mapping-files/check", post(check_mapping_file))
        .route("/config/mapping-files/{*name}", put(save_mapping_file))
        .layer(DefaultBodyLimit::max(MAX_MAPPING_FILE_BODY_BYTES))
}

pub fn v1_api_mapping_files_register_with_permissions(app_state: &Arc<AppState>) -> Router<Arc<AppState>> {
    let read = Router::new()
        .route("/config/mapping-files", get(list_mapping_files))
        .layer(permission_layer!(app_state, Permission::ConfigRead));
    let write = Router::new()
        .route("/config/mapping-files/check", post(check_mapping_file))
        .route("/config/mapping-files/{*name}", put(save_mapping_file))
        .layer(permission_layer!(app_state, Permission::ConfigWrite))
        .layer(DefaultBodyLimit::max(MAX_MAPPING_FILE_BODY_BYTES));
    Router::new().merge(read).merge(write)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        http::{Method, Request},
    };
    use tower::ServiceExt;

    const EMPTY_SOURCES: &str = "inputs: []\nsources: []\n";

    const SPORTS: &str = "mappings:\n  mapping:\n    - id: sports\n      mapper:\n        - filter: 'Name ~ \".*\"'\n          script: |\n            @Group = \"Sports\"\n";

    const SPORTS_WITH_COMMENT: &str =
        "# keep this comment\nmappings:\n  mapping:\n    - id: sports\n      mapper:\n        - filter: 'Name ~ \".*\"'\n          script: |\n            @Group = \"Sports\"\n";

    fn hash_of_text(text: &str) -> String { blake3::hash(text.as_bytes()).to_hex().to_string() }

    struct Setup {
        dir: tempfile::TempDir,
        router: Router<()>,
        app_state: Arc<AppState>,
    }

    impl Setup {
        fn root(&self) -> &std::path::Path { self.dir.path() }
        fn file(&self, relative: &str) -> PathBuf { self.root().join(relative) }
        fn read(&self, relative: &str) -> Vec<u8> { std::fs::read(self.file(relative)).expect("read test file") }
    }

    /// Builds a state whose mapping configuration is a directory
    /// `files` below the temp root, or the single file `mapping.yml`
    /// when `single_file` is set (the one entry of `files`).
    fn setup(files: &[(&str, &str)], sources: &str, single_file: bool) -> Setup {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        std::fs::write(root.join("source.yml"), sources).expect("write source.yml");
        let mapping_path = if single_file {
            let path = root.join("mapping.yml");
            std::fs::write(&path, files[0].1).expect("write mapping file");
            path
        } else {
            let mapping_dir = root.join("mappings.d");
            std::fs::create_dir_all(&mapping_dir).expect("create mapping dir");
            for (name, text) in files {
                let path = mapping_dir.join(name);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).expect("create mapping subdir");
                }
                std::fs::write(&path, text).expect("write mapping file");
            }
            mapping_dir
        };
        let template_path = root.join("template.yml");
        let storage_dir = root.join("storage");
        let backup_dir = root.join("backup");
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");
        let config = crate::model::Config {
            storage_dir: storage_dir.to_string_lossy().into_owned(),
            backup_dir: Some(backup_dir.to_string_lossy().into_owned()),
            mapping_path: Some(mapping_path.to_string_lossy().into_owned()),
            template_path: Some(template_path.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let app_state = crate::api::model::create_test_app_state(config);
        let mut paths = (**app_state.app_config.paths.load()).clone();
        paths.config_path = root.to_string_lossy().into_owned();
        paths.config_file_path = root.join("config.yml").to_string_lossy().into_owned();
        paths.sources_file_path = root.join("source.yml").to_string_lossy().into_owned();
        paths.mapping_file_path = Some(mapping_path.to_string_lossy().into_owned());
        paths.template_file_path = Some(template_path.to_string_lossy().into_owned());
        app_state.app_config.paths.store(Arc::new(paths));
        let router = v1_api_mapping_files_register(Router::new()).with_state(Arc::clone(&app_state));
        Setup { dir, router, app_state }
    }

    async fn call(
        router: Router<()>,
        method: Method,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, String) {
        let mut builder = Request::builder().method(method).uri(uri);
        let body = match &body {
            Some(value) => {
                builder = builder.header(axum::http::header::CONTENT_TYPE, "application/json");
                Body::from(serde_json::to_vec(value).expect("serialize request"))
            }
            None => Body::empty(),
        };
        let response = router.oneshot(builder.body(body).expect("build request")).await.expect("request failed");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.expect("read body");
        (status, String::from_utf8(bytes.to_vec()).expect("response is utf-8"))
    }

    fn save_body(text: &str, hash: &str) -> serde_json::Value { serde_json::json!({ "text": text, "hash": hash }) }

    #[tokio::test]
    async fn get_lists_directory_in_merge_order_with_ids_text_and_hash() {
        let beta = "mappings:\n  mapping:\n    - id: beta\n";
        let setup = setup(&[("b.yml", beta), ("a.yml", SPORTS)], EMPTY_SOURCES, false);

        let (status, body) = call(setup.router.clone(), Method::GET, "/config/mapping-files", None).await;

        assert_eq!(status, StatusCode::OK);
        let files: Vec<MappingFileDto> = serde_json::from_str(&body).expect("list body");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].name, "a.yml");
        assert_eq!(files[0].text, SPORTS);
        assert_eq!(files[0].hash, hash_of_text(SPORTS));
        assert_eq!(files[0].mapping_ids, vec!["sports".to_string()]);
        assert_eq!(files[1].name, "b.yml");
        assert_eq!(files[1].mapping_ids, vec!["beta".to_string()]);
    }

    #[tokio::test]
    async fn get_missing_mapping_file_lists_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        std::fs::write(root.join("source.yml"), EMPTY_SOURCES).expect("write source.yml");
        let config = crate::model::Config {
            storage_dir: root.join("storage").to_string_lossy().into_owned(),
            backup_dir: Some(root.join("backup").to_string_lossy().into_owned()),
            mapping_path: Some(root.join("mapping.yml").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let app_state = crate::api::model::create_test_app_state(config);
        let mut paths = (**app_state.app_config.paths.load()).clone();
        paths.config_path = root.to_string_lossy().into_owned();
        paths.sources_file_path = root.join("source.yml").to_string_lossy().into_owned();
        paths.mapping_file_path = Some(root.join("mapping.yml").to_string_lossy().into_owned());
        app_state.app_config.paths.store(Arc::new(paths));
        let router = v1_api_mapping_files_register(Router::new()).with_state(app_state);

        let (status, body) = call(router, Method::GET, "/config/mapping-files", None).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "[]");
    }

    #[tokio::test]
    async fn put_saves_byte_for_byte_and_keeps_comments() {
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);
        let updated = SPORTS_WITH_COMMENT.replace("\"Sports\"", "\"News\"");

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body(&updated, &hash_of_text(SPORTS))),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "body: {body}");
        let saved: MappingFileSavedDto = serde_json::from_str(&body).expect("saved body");
        assert_eq!(saved.name, "a.yml");
        assert_eq!(saved.hash, hash_of_text(&updated));
        assert_eq!(setup.read("mappings.d/a.yml"), updated.as_bytes());
        let backups: Vec<_> = std::fs::read_dir(setup.file("backup")).expect("backup dir").collect();
        assert_eq!(backups.len(), 1, "the replaced file must be backed up");
    }

    #[tokio::test]
    async fn put_with_stale_hash_conflicts_and_leaves_file_unchanged() {
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);
        let updated = SPORTS.replace("\"Sports\"", "\"News\"");

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body(&updated, &hash_of_text("something else"))),
        )
        .await;

        assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
        let error: MappingFileErrorDto = serde_json::from_str(&body).expect("error body");
        assert_eq!(error.file.as_deref(), Some("a.yml"));
        assert_eq!(error.hash.as_deref(), Some(hash_of_text(SPORTS).as_str()));
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());
    }

    #[tokio::test]
    async fn put_invalid_yaml_is_refused_with_file_and_leaves_file_unchanged() {
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);
        let invalid = "mappings:\n  mapping: [sports\n";

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body(invalid, &hash_of_text(SPORTS))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        let error: MappingFileErrorDto = serde_json::from_str(&body).expect("error body");
        assert!(error.line.is_some() && !error.in_script, "the position is in the file");
        assert_eq!(error.file.as_deref(), Some("a.yml"));
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());
    }

    #[tokio::test]
    async fn put_invalid_dsl_reports_script_position_and_leaves_file_unchanged() {
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);
        let invalid = SPORTS.replace("@Group = \"Sports\"", "@Group =");

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body(&invalid, &hash_of_text(SPORTS))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        let error: MappingFileErrorDto = serde_json::from_str(&body).expect("error body");
        assert_eq!(error.file.as_deref(), Some("a.yml"));
        assert_eq!(error.line, Some(1));
        assert!(error.in_script, "the position is in the script");
        assert_eq!(error.column, Some(9));
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());
    }

    #[tokio::test]
    async fn put_invalid_filter_leaves_file_unchanged() {
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);
        let invalid = SPORTS.replace("'Name ~ \".*\"'", "'Name ~ unquoted'");

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body(&invalid, &hash_of_text(SPORTS))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        let error: MappingFileErrorDto = serde_json::from_str(&body).expect("error body");
        assert_eq!(error.file.as_deref(), Some("a.yml"));
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());
    }

    #[tokio::test]
    async fn put_invalid_rhai_leaves_file_unchanged() {
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);
        let invalid = "mappings:\n  mapping:\n    - id: sports\n      mapper:\n        - type: rhai\n          filter: 'Name ~ \".*\"'\n          script: |\n            let x = ;\n";

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body(invalid, &hash_of_text(SPORTS))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        let error: MappingFileErrorDto = serde_json::from_str(&body).expect("error body");
        assert!(error.error.contains("sports"), "error must name the mapping: {}", error.error);
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());
    }

    #[tokio::test]
    async fn put_stage_conflict_across_files_leaves_both_unchanged() {
        let other = "mappings:\n  mapping:\n    - id: sports\n      stage: processing\n";
        let setup = setup(&[("a.yml", SPORTS), ("b.yml", other)], EMPTY_SOURCES, false);
        let conflicting = "mappings:\n  mapping:\n    - id: sports\n      stage: after_epg\n";

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/b.yml",
            Some(save_body(conflicting, &hash_of_text(other))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        let error: MappingFileErrorDto = serde_json::from_str(&body).expect("error body");
        assert!(error.error.contains("sports"), "error must name the mapping: {}", error.error);
        assert!(error.error.contains("conflicting stages"), "unexpected error: {}", error.error);
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());
        assert_eq!(setup.read("mappings.d/b.yml"), other.as_bytes());
    }

    const SOURCES_USING_SPORTS: &str = "inputs:\n  - name: demo\n    type: m3u\n    url: http://provider.example/test.m3u\nsources:\n  - inputs: [demo]\n    targets:\n      - name: Main\n        output:\n          - type: m3u\n        mapping:\n          - sports\n";

    #[tokio::test]
    async fn put_removing_a_used_mapping_id_names_the_targets_and_leaves_file_unchanged() {
        let setup = setup(&[("a.yml", SPORTS)], SOURCES_USING_SPORTS, false);
        let without_sports = "mappings:\n  mapping:\n    - id: news\n";

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body(without_sports, &hash_of_text(SPORTS))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        let error: MappingFileErrorDto = serde_json::from_str(&body).expect("error body");
        assert!(error.error.contains("sports"), "error must name the removed id: {}", error.error);
        assert!(error.error.contains("Main"), "error must name the target: {}", error.error);
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());
    }

    #[tokio::test]
    async fn check_validates_without_writing() {
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);
        let invalid_rhai = "mappings:\n  mapping:\n    - id: sports\n      mapper:\n        - type: rhai\n          filter: 'Name ~ \".*\"'\n          script: |\n            let x = ;\n";

        let (status, body) = call(
            setup.router.clone(),
            Method::POST,
            "/config/mapping-files/check",
            Some(serde_json::json!({ "name": "a.yml", "text": invalid_rhai })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());

        let updated = SPORTS.replace("\"Sports\"", "\"News\"");
        let (status, body) = call(
            setup.router.clone(),
            Method::POST,
            "/config/mapping-files/check",
            Some(serde_json::json!({ "name": "a.yml", "text": updated, "hash": hash_of_text(SPORTS) })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let result: MappingFileCheckResultDto = serde_json::from_str(&body).expect("check body");
        assert!(result.valid);
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes(), "check must not write");
    }

    #[tokio::test]
    async fn path_tricks_and_unknown_names_are_refused() {
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);
        for (name, expected) in [
            ("../source.yml", StatusCode::BAD_REQUEST),
            ("/abs.yml", StatusCode::BAD_REQUEST),
            ("a\\b.yml", StatusCode::BAD_REQUEST),
            ("missing.yml", StatusCode::NOT_FOUND),
        ] {
            let (status, body) = call(
                setup.router.clone(),
                Method::POST,
                "/config/mapping-files/check",
                Some(serde_json::json!({ "name": name, "text": SPORTS })),
            )
            .await;
            assert_eq!(status, expected, "name {name}: body: {body}");
        }
        assert_eq!(setup.read("source.yml"), EMPTY_SOURCES.as_bytes());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_leaving_the_directory_is_refused() {
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);
        let outside = setup.root().join("outside.yml");
        std::fs::write(&outside, SPORTS).expect("write outside file");
        std::os::unix::fs::symlink(&outside, setup.file("mappings.d/evil.yml")).expect("create symlink");

        let (status, body) = call(
            setup.router.clone(),
            Method::POST,
            "/config/mapping-files/check",
            Some(serde_json::json!({ "name": "evil.yml", "text": SPORTS })),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/evil.yml",
            Some(save_body(SPORTS, &hash_of_text(SPORTS))),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert_eq!(std::fs::read(&outside).expect("read outside"), SPORTS.as_bytes());
    }

    #[tokio::test]
    async fn single_file_configuration_lists_and_saves() {
        let setup = setup(&[("mapping.yml", SPORTS)], EMPTY_SOURCES, true);

        let (status, body) = call(setup.router.clone(), Method::GET, "/config/mapping-files", None).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let files: Vec<MappingFileDto> = serde_json::from_str(&body).expect("list body");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "mapping.yml");
        assert_eq!(files[0].mapping_ids, vec!["sports".to_string()]);

        let updated = SPORTS.replace("\"Sports\"", "\"News\"");
        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/mapping.yml",
            Some(save_body(&updated, &hash_of_text(SPORTS))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(setup.read("mapping.yml"), updated.as_bytes());
    }

    #[tokio::test]
    async fn get_non_utf8_file_is_marked_unreadable_while_others_stay_usable() {
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);
        let broken: [u8; 3] = [0xff, 0xfe, 0x00];
        std::fs::write(setup.file("mappings.d/b.yml"), broken).expect("write non-utf8");

        let (status, body) = call(setup.router.clone(), Method::GET, "/config/mapping-files", None).await;

        assert_eq!(status, StatusCode::OK, "body: {body}");
        let value: serde_json::Value = serde_json::from_str(&body).expect("list body");
        let files = value.as_array().expect("list");
        assert_eq!(files.len(), 2);
        let (good, bad) = (&files[0], &files[1]);
        assert_eq!(good["name"], "a.yml");
        assert_eq!(good["text"], SPORTS);
        assert_eq!(good["unreadable"], false);
        assert_eq!(bad["name"], "b.yml");
        assert_eq!(bad["unreadable"], true);
        assert_eq!(bad["text"], "");
        assert_eq!(bad["hash"], blake3::hash(&broken).to_hex().to_string());
    }

    #[tokio::test]
    async fn put_oversized_text_is_refused() {
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);
        let oversized = "x".repeat(MAX_MAPPING_FILE_TEXT_BYTES + 1);

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body(&oversized, &hash_of_text(SPORTS))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert!(body.contains("too large"), "unexpected body: {body}");
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());
    }

    #[tokio::test]
    async fn put_changing_an_inline_template_updates_the_target_filters_that_use_it() {
        let sources = "inputs:\n  - name: feed\n    type: m3u\n    url: http://origin.example/list.m3u\nsources:\n  - inputs:\n      - feed\n    targets:\n      - name: Main\n        filter: 'Group ~ \"!KEEP!\"'\n        output:\n          - type: m3u\n";
        let with_template = |value: &str| {
            format!("mappings:\n  templates:\n    - name: KEEP\n      value: '{value}'\n  mapping:\n    - id: sports\n")
        };
        let before = with_template("Sports");
        let setup = setup(&[("a.yml", before.as_str())], sources, false);
        ConfigFile::load_sources(&setup.app_state).await.expect("load sources");
        let filter = || {
            let sources = setup.app_state.app_config.sources.load();
            format!("{:?}", sources.sources[0].targets[0].filter)
        };
        assert!(filter().contains("Sports"), "{}", filter());

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body(&with_template("News"), &hash_of_text(&before))),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert!(filter().contains("News") && !filter().contains("Sports"), "{}", filter());
    }

    #[tokio::test]
    async fn put_with_inline_templates_saves_and_duplicate_templates_are_refused() {
        let with_templates = "mappings:\n  templates:\n    - name: GROUP\n      value: '\"Sports\"'\n  mapping:\n    - id: sports\n      mapper:\n        - filter: 'Name ~ \".*\"'\n          script: |\n            @Group = !GROUP!\n";
        let setup = setup(&[("a.yml", with_templates)], EMPTY_SOURCES, false);

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body(with_templates, &hash_of_text(with_templates))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");

        let duplicate =
            "mappings:\n  templates:\n    - name: GROUP\n      value: '\"Other\"'\n  mapping:\n    - id: other\n";
        std::fs::write(setup.file("mappings.d/b.yml"), duplicate).expect("write b.yml");
        let (status, body) = call(
            setup.router.clone(),
            Method::POST,
            "/config/mapping-files/check",
            Some(serde_json::json!({ "name": "a.yml", "text": with_templates })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert!(body.contains("GROUP"), "unexpected body: {body}");
    }

    #[tokio::test]
    async fn env_references_are_never_resolved_in_answers_or_on_disk() {
        std::env::set_var("TULIPROX_MF_SECRET_A", "topsecret-value-a");
        let with_env = SPORTS.replace("\"Sports\"", "\"${env:TULIPROX_MF_SECRET_A}\"");
        let setup = setup(&[("a.yml", &with_env)], EMPTY_SOURCES, false);

        let (status, body) = call(setup.router.clone(), Method::GET, "/config/mapping-files", None).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert!(body.contains("${env:TULIPROX_MF_SECRET_A}"), "body: {body}");
        assert!(!body.contains("topsecret-value-a"), "secret leaked in body: {body}");

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body(&with_env, &hash_of_text(&with_env))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert!(!body.contains("topsecret-value-a"), "secret leaked in body: {body}");
        assert_eq!(setup.read("mappings.d/a.yml"), with_env.as_bytes());
    }

    #[tokio::test]
    async fn env_values_never_reach_error_answers() {
        std::env::set_var("TULIPROX_MF_SECRET_B", "s3cr3t([broken");
        let with_env =
            "mappings:\n  mapping:\n    - id: sports\n      mapper:\n        - filter: 'Name ~ \".*\"'\n          script: |\n            @Group = @Title ~ \"${env:TULIPROX_MF_SECRET_B}\"\n";
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body(with_env, &hash_of_text(SPORTS))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert!(!body.contains("s3cr3t"), "secret leaked in body: {body}");
        assert!(body.contains("${env:TULIPROX_MF_SECRET_B}"), "body: {body}");
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());
    }

    #[tokio::test]
    async fn put_invalid_dsl_after_an_env_reference_reports_the_raw_column() {
        std::env::set_var("TULIPROX_MF_C5", "x");
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);
        let raw_script = "@Group = \"${env:TULIPROX_MF_C5}\" ?";
        let invalid = format!(
            "mappings:\n  mapping:\n    - id: sports\n      mapper:\n        - filter: 'Name ~ \".*\"'\n          script: |\n            {raw_script}\n"
        );
        let expected_column = raw_script.find('?').expect("question mark") + 1;

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body(&invalid, &hash_of_text(SPORTS))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        let error: MappingFileErrorDto = serde_json::from_str(&body).expect("error body");
        assert_eq!(error.line, Some(1));
        assert!(error.in_script, "the position is in the script");
        assert_eq!(error.column, Some(expected_column), "body: {body}");
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());
        std::env::remove_var("TULIPROX_MF_C5");
    }

    #[test]
    fn redaction_covers_multiline_and_escaped_env_values() {
        std::env::set_var("TULIPROX_MF_C4", "first line\nsecond 'secret' line");
        let texts = vec!["${env:TULIPROX_MF_C4}".to_string()];
        let escaped = "error near first line\\nsecond ''secret'' line end";
        let redacted = redact_env_values(escaped, &texts);
        assert!(!redacted.contains("first line"), "escaped value leaked: {redacted}");
        assert!(!redacted.contains("secret"), "escaped value leaked: {redacted}");
        let raw = "error near first line\nsecond 'secret' line end";
        let numbered = redact_env_values("3 | first line\n4 | second 'secret' line", &texts);
        assert!(!numbered.contains("first line") && !numbered.contains("secret"), "snippet leaked: {numbered}");
        let redacted = redact_env_values(raw, &texts);
        assert!(!redacted.contains("first line"), "raw value leaked: {redacted}");
        assert!(!redacted.contains("secret"), "raw value leaked: {redacted}");
        std::env::remove_var("TULIPROX_MF_C4");
    }

    #[tokio::test]
    async fn put_removing_a_used_id_is_refused_when_the_previous_file_is_broken() {
        use tuliprox_core::model::{CompiledMapping, CompiledTargetMappings, SourcesConfig};
        let broken = "mappings:\n  mapping: [broken\n";
        let setup = setup(&[("a.yml", broken)], SOURCES_USING_SPORTS, false);
        let dto: SourcesConfigDto = shared::utils::yaml_from_str(SOURCES_USING_SPORTS).expect("live sources dto");
        let sources = SourcesConfig::try_from(&dto).expect("live sources");
        let compiled = CompiledTargetMappings::new(vec![std::sync::Arc::new(CompiledMapping {
            id: "sports".to_string(),
            ..Default::default()
        })]);
        sources.sources[0].targets[0].mapping.store(Some(std::sync::Arc::new(compiled)));
        setup.app_state.app_config.sources.store(std::sync::Arc::new(sources));
        let without_sports = "mappings:\n  mapping:\n    - id: news\n";

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body(without_sports, &hash_of_text(broken))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        let error: MappingFileErrorDto = serde_json::from_str(&body).expect("error body");
        assert!(error.error.contains("sports"), "error must name the removed id: {}", error.error);
        assert!(error.error.contains("Main"), "error must name the target: {}", error.error);
        assert_eq!(setup.read("mappings.d/a.yml"), broken.as_bytes());
    }

    #[tokio::test]
    async fn put_rollback_keeps_the_former_mode_and_says_the_reload_failed() {
        use tuliprox_core::model::NamedProxyConfig;
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);
        let duplicate = || NamedProxyConfig {
            name: "dup".into(),
            direct: true,
            proxy: None,
            providers: Vec::new(),
            inputs: Vec::new(),
            aliases: Vec::new(),
        };
        let mut config = (*setup.app_state.app_config.config.load_full()).clone();
        config.proxies = vec![duplicate(), duplicate()];
        setup.app_state.app_config.config.store(std::sync::Arc::new(config));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(setup.file("mappings.d/a.yml"), std::fs::Permissions::from_mode(0o640))
                .expect("set mode");
        }
        let with_template = "mappings:\n  templates:\n    - name: sports_group\n      value: Sports\n  mapping:\n    - id: sports\n      mapper:\n        - filter: 'Name ~ \".*\"'\n          script: |\n            @Group = \"Sports\"\n";

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body(with_template, &hash_of_text(SPORTS))),
        )
        .await;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "body: {body}");
        assert!(body.contains("reloading it failed"), "body: {body}");
        assert!(!body.contains("the previous file was restored"), "body: {body}");
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(setup.file("mappings.d/a.yml")).expect("metadata").permissions().mode();
            assert_eq!(mode & 0o777, 0o640);
        }
    }

    #[tokio::test]
    async fn two_concurrent_saves_exactly_one_wins() {
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);
        let first_text = SPORTS.replace("\"Sports\"", "\"News\"");
        let second_text = SPORTS.replace("\"Sports\"", "\"Docs\"");
        let hash = hash_of_text(SPORTS);

        let router_one = setup.router.clone();
        let router_two = setup.router.clone();
        let first = first_text.clone();
        let second = second_text.clone();
        let hash_one = hash.clone();
        let handle_one = tokio::spawn(async move {
            call(router_one, Method::PUT, "/config/mapping-files/a.yml", Some(save_body(&first, &hash_one))).await.0
        });
        let handle_two = tokio::spawn(async move {
            call(router_two, Method::PUT, "/config/mapping-files/a.yml", Some(save_body(&second, &hash))).await.0
        });
        let mut statuses =
            vec![handle_one.await.expect("first save task"), handle_two.await.expect("second save task")];
        statuses.sort_by_key(StatusCode::as_u16);

        assert_eq!(statuses, vec![StatusCode::OK, StatusCode::CONFLICT]);
        let on_disk = setup.read("mappings.d/a.yml");
        assert!(
            on_disk == first_text.as_bytes() || on_disk == second_text.as_bytes(),
            "the winner's text must be on disk"
        );
    }

    #[tokio::test]
    async fn the_list_never_resolves_an_env_reference_in_a_mapping_id() {
        std::env::set_var("TULIPROX_MF_LISTED_ID", "resolved-id");
        let text = SPORTS.replace("id: sports", "id: \"${env:TULIPROX_MF_LISTED_ID}\"");
        let setup = setup(&[("a.yml", &text)], EMPTY_SOURCES, false);

        let (status, body) = call(setup.router.clone(), Method::GET, "/config/mapping-files", None).await;

        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("resolved-id"), "body: {body}");
        let files: Vec<MappingFileDto> = serde_json::from_str(&body).expect("list body");
        assert_eq!(files[0].mapping_ids, vec!["${env:TULIPROX_MF_LISTED_ID}".to_string()]);
        std::env::remove_var("TULIPROX_MF_LISTED_ID");
    }

    #[tokio::test]
    async fn an_unreadable_source_file_never_shows_its_content() {
        let sources = "inputs:\n  - name: one\n    password: plain-provider-secret\n    type: [\n";
        let setup = setup(&[("a.yml", SPORTS)], sources, false);

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body(SPORTS_WITH_COMMENT, &hash_of_text(SPORTS))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("source.yml can't be read"), "body: {body}");
        assert!(!body.contains("plain-provider-secret"), "body: {body}");
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());
    }

    #[tokio::test]
    async fn a_missing_source_file_refuses_the_save() {
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);
        std::fs::remove_file(setup.file("source.yml")).expect("remove source.yml");

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body(SPORTS_WITH_COMMENT, &hash_of_text(SPORTS))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("source.yml can't be read"), "body: {body}");
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());
    }

    #[tokio::test]
    async fn a_broken_template_file_never_shows_its_content() {
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);
        std::fs::write(setup.file("template.yml"), "templates:\n  - name: plain-template-secret\n    value: [\n")
            .expect("write template.yml");

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body(SPORTS_WITH_COMMENT, &hash_of_text(SPORTS))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("The template file can't be read"), "body: {body}");
        assert!(!body.contains("plain-template-secret"), "body: {body}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_used_mapping_can_not_be_removed_through_a_second_name() {
        let setup = setup(&[("b.yml", SPORTS)], SOURCES_USING_SPORTS, false);
        std::os::unix::fs::symlink("b.yml", setup.file("mappings.d/a.yml")).expect("link");

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body("mappings:\n  mapping: []\n", &hash_of_text(SPORTS))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert_eq!(setup.read("mappings.d/b.yml"), SPORTS.as_bytes());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn links_are_written_through_and_never_serve_a_file_outside() {
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);
        std::fs::create_dir(setup.file("mappings.d/.data")).expect("create data dir");
        std::fs::rename(setup.file("mappings.d/a.yml"), setup.file("mappings.d/.data/a.txt")).expect("move file");
        std::os::unix::fs::symlink(".data/a.txt", setup.file("mappings.d/a.yml")).expect("inner link");
        std::fs::write(setup.file("outside.yml"), "# outside-secret\nmappings:\n  mapping: []\n")
            .expect("write outside");
        std::os::unix::fs::symlink("../outside.yml", setup.file("mappings.d/b.yml")).expect("outer link");

        let (status, body) = call(setup.router.clone(), Method::GET, "/config/mapping-files", None).await;
        assert_eq!(status, StatusCode::OK);
        let files: Vec<MappingFileDto> = serde_json::from_str(&body).expect("list body");
        assert_eq!(files.iter().map(|file| file.name.as_str()).collect::<Vec<_>>(), vec!["a.yml"]);
        assert!(!body.contains("outside-secret"), "body: {body}");

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/mapping-files/a.yml",
            Some(save_body(SPORTS_WITH_COMMENT, &hash_of_text(SPORTS))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert!(setup.file("mappings.d/a.yml").is_symlink(), "the link stays a link");
        assert_eq!(setup.read("mappings.d/.data/a.txt"), SPORTS_WITH_COMMENT.as_bytes());
    }
}
