use super::v1_api_config_files::{
    check_text_size, config_files_context, error_response, file_error, file_for_path_in_message, live_mapping_ids,
    plain_error, read_sources_dto, read_texts, redact_env_values_and, register_config_files,
    register_config_files_with_permissions, resolve_entry, validation_error, yaml_error_position, ConfigFileKind,
    ConfigFilesContext, ReadTexts, ValidationError,
};
pub(crate) use super::v1_api_config_files::{redact_env_values, related_texts};
#[cfg(test)]
pub(crate) use crate::api::config_file::ConfigFile;
pub(crate) use crate::api::model::AppState;
pub(crate) use axum::http::StatusCode;
use axum::{
    extract::State,
    response::{IntoResponse, Response},
    Json, Router,
};
use log::error;
#[cfg(test)]
pub(crate) use shared::model::{ConfigFileCheckResultDto, ConfigFileDto, ConfigFileSavedDto};
use shared::{
    foundation::{get_field_value, MapperParsePosition, MapperScript},
    model::{
        ConfigFileErrorDto, FieldGetAccessor, HdHomeRunDeviceOverview, HeaderField, ItemField,
        MappingTestAddedChannelDto, MappingTestChangedFieldDto, MappingTestChannelDto, MappingTestRequestDto,
        MappingTestResultDto, MappingsDto, PatternTemplate, PlaylistItem, Prepare, SourcesConfigDto,
    },
};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tuliprox_core::model::{CompiledMapping, CompiledMappings};
use tuliprox_processing::processor::{map_channel, ChannelMappingOutcome};
use tuliprox_repository::{load_input_playlist_as, PlaylistSource};

#[cfg(test)]
const MAX_MAPPING_FILE_TEXT_BYTES: usize = super::v1_api_config_files::MAX_CONFIG_FILE_TEXT_BYTES;

pub(crate) struct MappingValidationInput {
    /// Name, path and text (with the changes applied) of every file.
    pub(crate) files: Vec<(String, PathBuf, String)>,
    pub(crate) replaced_names: Vec<String>,
    pub(crate) replaced_previous_texts: Vec<Option<String>>,
    /// Ids of the mappings compiled into the live targets. Used when a
    /// previous file cannot be parsed and its ids are otherwise unknown.
    pub(crate) live_mapping_ids: Vec<String>,
    pub(crate) template_path: String,
    pub(crate) sources_path: String,
    pub(crate) hdhr: Option<HdHomeRunDeviceOverview>,
}

/// Finds the file whose own preparation fails and, for a mapper syntax
/// error in that file, the position of the error in the script text. The
/// parsed DTOs hold env-resolved scripts, so the position is read from the
/// script as written in `raw_texts` (aligned with `parsed`): a resolved
/// reference before the error would shift its column. Without a raw script
/// that fails the same way, no position is reported.
pub(crate) fn attribute_prepare_error(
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

pub(crate) fn mapping_id_in_message(message: &str) -> Option<String> {
    let start = message.find("Mapping '")? + "Mapping '".len();
    let rest = &message[start..];
    let end = rest.find('\'')?;
    Some(rest[..end].to_string())
}

/// The file holding the mapping a compile error names, when known.
pub(crate) fn mapping_compile_file(message: &str, parsed: &[(String, PathBuf, MappingsDto)]) -> Option<String> {
    mapping_id_in_message(message).and_then(|id| {
        parsed
            .iter()
            .find(|(_, _, dto)| dto.mappings.mapping.iter().any(|mapping| mapping.id == id))
            .map(|(name, _, _)| name.clone())
    })
}

/// Validates the complete mapping set held in `input`, in memory, with the
/// preparation of the normal config load: YAML parse, template merge and
/// preparation, sources preparation, mapping merge (stage conflicts),
/// filter and mapper preparation, Rhai compilation, and the check that no
/// mapping removed by the replacement is still used by a target.
pub(crate) fn validate_mapping_set(input: &MappingValidationInput) -> Result<(), ValidationError> {
    validate_and_compile_mapping_set(input).map(|_| ())
}

/// The validation of [`validate_mapping_set`], keeping the compiled
/// mappings for callers that preview a mapping without saving it.
pub(crate) fn validate_and_compile_mapping_set(
    input: &MappingValidationInput,
) -> Result<CompiledMappings, ValidationError> {
    let mut parsed: Vec<(String, PathBuf, MappingsDto)> = Vec::with_capacity(input.files.len());
    for (name, path, text) in &input.files {
        match tuliprox_core::utils::parse_mappings_text(text, true) {
            Ok(dto) => parsed.push((name.clone(), path.clone(), dto)),
            Err(err) => {
                let (line, column) = yaml_error_position::<MappingsDto>(text);
                // The parser quotes the text around an error. Only the edited text may come back.
                let message = if input.replaced_names.iter().any(|replaced| replaced == name) {
                    err.to_string()
                } else {
                    format!("Mapping file '{name}' can't be read, correct it first")
                };
                return Err(ValidationError { message, file: Some(name.clone()), line, column, in_script: false });
            }
        }
    }

    let mut sources_dto = read_sources_dto(&input.sources_path)?;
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
        let candidates: Vec<(String, PathBuf)> =
            input.files.iter().map(|(name, path, _)| (name.clone(), path.clone())).collect();
        let file = file_for_path_in_message(&message, &candidates);
        validation_error(message, file)
    })?;

    let mut prepared_merged = merged.clone();
    if let Err(err) = prepared_merged.mappings.prepare(prepared_templates.as_deref()) {
        let raw_texts: Vec<String> = input.files.iter().map(|(_, _, text)| text.clone()).collect();
        let (file, line, column) = attribute_prepare_error(&parsed, prepared_templates.as_deref(), &raw_texts);
        return Err(ValidationError { message: err.to_string(), file, line, column, in_script: line.is_some() });
    }
    let compiled = CompiledMappings::try_from(&prepared_merged).map_err(|err| {
        let message = err.to_string();
        let file = mapping_compile_file(&message, &parsed);
        validation_error(message, file)
    })?;

    check_removed_ids(input, &parsed, &merged, &target_usage)?;
    Ok(compiled)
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

/// Refuses changes that drop a mapping id a target still uses.
fn check_removed_ids(
    input: &MappingValidationInput,
    parsed: &[(String, PathBuf, MappingsDto)],
    merged: &MappingsDto,
    target_usage: &HashMap<String, Vec<String>>,
) -> Result<(), ValidationError> {
    let new_ids: HashSet<&str> = merged.mappings.mapping.iter().map(|mapping| mapping.id.as_str()).collect();
    let mut old_ids: HashSet<String> = HashSet::new();
    for (name, _, dto) in parsed {
        if input.replaced_names.iter().any(|replaced| replaced == name) {
            continue;
        }
        old_ids.extend(dto.mappings.mapping.iter().map(|mapping| mapping.id.clone()));
    }
    let mut used_live_fallback = false;
    for previous in &input.replaced_previous_texts {
        match previous.as_deref().and_then(|text| tuliprox_core::utils::parse_mappings_text(text, true).ok()) {
            Some(dto) => old_ids.extend(dto.mappings.mapping.iter().map(|mapping| mapping.id.clone())),
            // The previous file cannot be parsed, so its ids are known only from the live mappings.
            // Without them a repair could drop a mapping that a target still uses.
            None if !used_live_fallback => {
                old_ids.extend(input.live_mapping_ids.iter().cloned());
                used_live_fallback = true;
            }
            None => {}
        }
    }
    let mut removed: Vec<&String> = old_ids.iter().filter(|id| !new_ids.contains(id.as_str())).collect();
    removed.sort();
    let file = (input.replaced_names.len() == 1).then(|| input.replaced_names[0].clone());
    for id in removed {
        if let Some(targets) = target_usage.get(id) {
            return Err(validation_error(
                format!("mapping '{id}' is used by target(s) {} and was removed", targets.join(", ")),
                file,
            ));
        }
    }
    Ok(())
}

pub fn v1_api_mapping_files_register(router: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    register_config_files(ConfigFileKind::Mapping, router)
}

pub fn v1_api_mapping_files_register_with_permissions(app_state: &Arc<AppState>) -> Router<Arc<AppState>> {
    register_config_files_with_permissions(ConfigFileKind::Mapping, app_state)
}

/// Lock key of the one-at-a-time guard for mapping test runs.
pub(crate) const MAPPING_TEST_RUN_LOCK_KEY: &str = "mapping-test-run";
/// Most stored channels one test run inspects.
const TEST_RUN_MAX_INSPECTED: usize = 20_000;
/// Time budget of one test run.
const TEST_RUN_TIME_BUDGET: Duration = Duration::from_secs(5);
/// Matched channels collected when the request carries no limit.
const TEST_RUN_DEFAULT_LIMIT: usize = 20;

/// The config fields a test run compares before and after the mapping.
/// Caption and quality only project the name and title, so they follow
/// those fields instead of listing as separate changes; a script that sets
/// the caption still reports it through the changed-field names.
const TEST_RUN_FIELDS: [ItemField; 12] = [
    ItemField::Group,
    ItemField::Name,
    ItemField::Title,
    ItemField::Genre,
    ItemField::Url,
    ItemField::Input,
    ItemField::Type,
    ItemField::EpgId,
    ItemField::Chno,
    ItemField::Rating,
    ItemField::Votes,
    ItemField::Year,
];

/// Previews the edited mapping text on the stored playlist of one input.
/// Only one run holds the guard; a second request answers 429 at once. The
/// guard moves into each blocking closure, so it stays held while that work
/// runs even when the request itself is already gone.
pub(crate) async fn mapping_test_run(
    State(app_state): State<Arc<AppState>>,
    Json(dto): Json<MappingTestRequestDto>,
) -> Response {
    let Ok(run_guard) = app_state.app_config.file_locks.try_write_lock_str(MAPPING_TEST_RUN_LOCK_KEY).await else {
        return plain_error(StatusCode::TOO_MANY_REQUESTS, "a mapping test run is already running".to_string());
    };
    run_mapping_test(&app_state, &dto, run_guard).await
}

async fn run_mapping_test(
    app_state: &Arc<AppState>,
    dto: &MappingTestRequestDto,
    run_guard: tuliprox_core::utils::FileWriteGuard,
) -> Response {
    if let Err(response) = check_text_size(ConfigFileKind::Mapping, &dto.text) {
        return *response;
    }
    let limit = dto.limit.unwrap_or(TEST_RUN_DEFAULT_LIMIT).clamp(1, 100);
    let search = dto.search.as_deref().map(str::trim).filter(|text| !text.is_empty()).map(str::to_lowercase);
    let ctx = config_files_context(app_state);
    let (entry, entries) = match resolve_entry(ConfigFileKind::Mapping, &ctx, &dto.name).await {
        Ok(resolved) => resolved,
        Err(response) => return *response,
    };
    let texts = match read_texts(ConfigFileKind::Mapping, &entries, &entry, &dto.text).await {
        Ok(texts) => texts,
        Err(response) => return *response,
    };
    let ((compiled, redaction_texts), run_guard) =
        match compile_edited_mapping(app_state, &dto.name, &ctx, texts, run_guard).await {
            Ok(pair) => pair,
            Err(response) => return *response,
        };
    // The panel sends the id as written in the text; the compiled mappings hold it resolved.
    let resolved_mapping_id = tuliprox_core::utils::resolve_env_var(&dto.mapping_id);
    let Some(mapping) = compiled.get_mapping(&resolved_mapping_id).or_else(|| compiled.get_mapping(&dto.mapping_id))
    else {
        return file_error(StatusCode::BAD_REQUEST, format!("unknown mapping '{}'", dto.mapping_id), &dto.name);
    };
    let input = {
        let sources = app_state.app_config.sources.load();
        sources.inputs.iter().find(|input| input.name.as_ref() == dto.input_name).map(Arc::clone)
    };
    let Some(input) = input else {
        return plain_error(StatusCode::NOT_FOUND, format!("unknown input '{}'", dto.input_name));
    };
    let persistence = input.get_download_input_type().persistence();
    let mut source = match load_input_playlist_as(&app_state.app_config, &input, None, persistence).await {
        Ok(source) => source,
        Err(err) => {
            return plain_error(
                StatusCode::BAD_REQUEST,
                format!(
                    "input '{}' has no stored playlist: {}",
                    dto.input_name,
                    redact_env_values(&err.to_string(), &redaction_texts)
                ),
            );
        }
    };
    if source.is_empty() {
        return plain_error(
            StatusCode::BAD_REQUEST,
            format!("input '{}' has no stored playlist; refresh the input first", dto.input_name),
        );
    }
    match tokio::task::spawn_blocking(move || {
        let _run_guard = run_guard;
        run_mapping_test_preview(source, &mapping, search.as_deref(), limit, &redaction_texts)
    })
    .await
    {
        Ok(result) => Json(result).into_response(),
        Err(err) => {
            error!("Mapping test run failed: {err}");
            plain_error(StatusCode::INTERNAL_SERVER_ERROR, "internal server error".to_string())
        }
    }
}

/// Validates the complete mapping set with the edited text in place of its
/// file, on a blocking task, and keeps the compiled mappings and the
/// redaction texts. A validation failure answers like the check endpoint.
async fn compile_edited_mapping(
    app_state: &Arc<AppState>,
    replaced_name: &str,
    ctx: &ConfigFilesContext,
    texts: ReadTexts,
    run_guard: tuliprox_core::utils::FileWriteGuard,
) -> Result<((CompiledMappings, Vec<String>), tuliprox_core::utils::FileWriteGuard), Box<Response>> {
    let previous_text = String::from_utf8(texts.target_bytes).ok();
    let files = texts.files;
    let hdhr = app_state.app_config.config.load().get_hdhr_device_overview();
    let live_ids = live_mapping_ids(app_state);
    let sources_path = ctx.sources_path.clone();
    let template_path = ctx.template_path.clone();
    let replaced_name = replaced_name.to_string();
    let validation = tokio::task::spawn_blocking(move || {
        let run_guard = run_guard;
        let mut redaction_texts = related_texts(&sources_path, &template_path);
        if let Some(previous) = &previous_text {
            redaction_texts.push(previous.clone());
        }
        redaction_texts.extend(files.iter().map(|(_, _, text)| text.clone()));
        let result = validate_and_compile_mapping_set(&MappingValidationInput {
            files,
            replaced_names: vec![replaced_name],
            replaced_previous_texts: vec![previous_text],
            live_mapping_ids: live_ids,
            template_path,
            sources_path,
            hdhr,
        });
        match result {
            Ok(compiled) => Ok(((compiled, redaction_texts), run_guard)),
            Err(mut err) => {
                err.message = redact_env_values(&err.message, &redaction_texts);
                Err(err)
            }
        }
    })
    .await;
    match validation {
        Ok(Ok(pair)) => Ok(pair),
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
            error!("Mapping test validation failed: {err}");
            Err(Box::new(plain_error(StatusCode::INTERNAL_SERVER_ERROR, "internal server error".to_string())))
        }
    }
}

/// Streams the stored playlist of one input through the compiled mapping
/// and keeps only the matched channels, until the result limit, the
/// inspection cap, or the time budget ends the run.
fn run_mapping_test_preview(
    mut source: PlaylistSource,
    mapping: &CompiledMapping,
    search: Option<&str>,
    limit: usize,
    redaction_texts: &[String],
) -> MappingTestResultDto {
    let started = Instant::now();
    let mut inspected = 0_usize;
    let mut matched = 0_usize;
    let mut stopped_early = false;
    let mut channels: Vec<MappingTestChannelDto> = Vec::new();
    for item in source.into_items() {
        if inspected >= TEST_RUN_MAX_INSPECTED || started.elapsed() > TEST_RUN_TIME_BUDGET {
            stopped_early = true;
            break;
        }
        inspected += 1;
        if let Some(needle) = search {
            let in_name = item.header.name.to_lowercase().contains(needle);
            let in_group = item.header.group.to_lowercase().contains(needle);
            if !in_name && !in_group {
                continue;
            }
        }
        let before = item.clone();
        let outcome = map_channel(item, mapping);
        if outcome.matched_rules == 0 {
            continue;
        }
        matched += 1;
        channels.push(test_channel_dto(&before, &outcome, redaction_texts));
        if matched >= limit {
            stopped_early = true;
            break;
        }
    }
    MappingTestResultDto { inspected, stopped_early, channels }
}

fn test_field_key(field: ItemField) -> &'static str {
    match field {
        ItemField::Group => "group",
        ItemField::Name => "name",
        ItemField::Title => "title",
        ItemField::Genre => "genre",
        ItemField::Url => "url",
        ItemField::Input => "input",
        ItemField::Type => "type",
        ItemField::Caption => "caption",
        ItemField::EpgId => "epg_id",
        ItemField::Chno => "chno",
        ItemField::Quality => "quality",
        ItemField::Rating => "rating",
        ItemField::Votes => "votes",
        ItemField::Year => "year",
    }
}

/// Removes the stream addresses of this channel and hides resolved env values.
/// A script can copy an address into any field, so every returned text goes
/// through this, not only the url field itself.
fn clean_test_text(text: &str, stream_urls: &[String], redaction_texts: &[String]) -> String {
    redact_env_values_and(text, redaction_texts, stream_urls)
}

fn test_channel_dto(
    before: &PlaylistItem,
    outcome: &ChannelMappingOutcome,
    redaction_texts: &[String],
) -> MappingTestChannelDto {
    let mut stream_urls: Vec<String> = Vec::new();
    let mut collect_urls = |item: &PlaylistItem| {
        for url in [&item.header.url, &item.header.input_url] {
            if !url.is_empty() && !stream_urls.iter().any(|known| known == url.as_ref()) {
                stream_urls.push(url.to_string());
            }
        }
    };
    collect_urls(before);
    if let Some(after) = &outcome.channel {
        collect_urls(after);
    }
    for item in &outcome.virtual_items {
        collect_urls(item);
    }
    let mut changed_fields: Vec<MappingTestChangedFieldDto> = Vec::new();
    if let Some(after) = &outcome.channel {
        for field in TEST_RUN_FIELDS {
            let old_value = get_field_value(before, field);
            let new_value = get_field_value(after, field);
            if old_value != new_value {
                let key = test_field_key(field);
                let (old_text, new_text) = if field == ItemField::Url {
                    (String::new(), String::new())
                } else {
                    (old_value.to_string(), new_value.to_string())
                };
                changed_fields.push(MappingTestChangedFieldDto {
                    field: key.to_string(),
                    old_value: clean_test_text(&old_text, &stream_urls, redaction_texts),
                    new_value: clean_test_text(&new_text, &stream_urls, redaction_texts),
                });
            }
        }
        for name in &outcome.changed_fields {
            let key = HeaderField::parse(name).map_or_else(|| name.to_lowercase(), |field| field.as_str().to_string());
            if changed_fields.iter().any(|changed| changed.field == key) {
                continue;
            }
            let old_value = before.header.get_field(name).map_or_else(String::new, |value| value.to_string());
            let new_value = after.header.get_field(name).map_or_else(String::new, |value| value.to_string());
            if old_value == new_value {
                continue;
            }
            let (old_text, new_text) = if key == "url" || key == "input_url" {
                (String::new(), String::new())
            } else {
                (old_value, new_value)
            };
            changed_fields.push(MappingTestChangedFieldDto {
                field: key,
                old_value: clean_test_text(&old_text, &stream_urls, redaction_texts),
                new_value: clean_test_text(&new_text, &stream_urls, redaction_texts),
            });
        }
        changed_fields.sort_by(|a, b| a.field.cmp(&b.field));
    }
    MappingTestChannelDto {
        name: clean_test_text(&before.header.name, &stream_urls, redaction_texts),
        group: clean_test_text(&before.header.group, &stream_urls, redaction_texts),
        changed_fields,
        added_channels: outcome
            .virtual_items
            .iter()
            .map(|item| MappingTestAddedChannelDto {
                name: clean_test_text(&item.header.name, &stream_urls, redaction_texts),
                group: clean_test_text(&item.header.group, &stream_urls, redaction_texts),
            })
            .collect(),
        matched_rules: outcome.matched_rules,
        diagnostics: outcome
            .diagnostics
            .iter()
            .map(|text| clean_test_text(text, &stream_urls, redaction_texts))
            .collect(),
    }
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
            let path = root.join(files[0].0);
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
        let files: Vec<ConfigFileDto> = serde_json::from_str(&body).expect("list body");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].name, "a.yml");
        assert_eq!(files[0].text, SPORTS);
        assert_eq!(files[0].hash, hash_of_text(SPORTS));
        assert_eq!(files[0].names, vec!["sports".to_string()]);
        assert_eq!(files[1].name, "b.yml");
        assert_eq!(files[1].names, vec!["beta".to_string()]);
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
        let saved: ConfigFileSavedDto = serde_json::from_str(&body).expect("saved body");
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
        let error: ConfigFileErrorDto = serde_json::from_str(&body).expect("error body");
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
        let error: ConfigFileErrorDto = serde_json::from_str(&body).expect("error body");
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
        let error: ConfigFileErrorDto = serde_json::from_str(&body).expect("error body");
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
        let error: ConfigFileErrorDto = serde_json::from_str(&body).expect("error body");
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
        let error: ConfigFileErrorDto = serde_json::from_str(&body).expect("error body");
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
        let error: ConfigFileErrorDto = serde_json::from_str(&body).expect("error body");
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
        let error: ConfigFileErrorDto = serde_json::from_str(&body).expect("error body");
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
        let result: ConfigFileCheckResultDto = serde_json::from_str(&body).expect("check body");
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
        // The configured file can have any extension.
        for name in ["mapping.yml", "mapping.conf"] {
            single_file_is_listed_and_saved(name).await;
        }
    }

    async fn single_file_is_listed_and_saved(name: &str) {
        let setup = setup(&[(name, SPORTS)], EMPTY_SOURCES, true);

        let (status, body) = call(setup.router.clone(), Method::GET, "/config/mapping-files", None).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let files: Vec<ConfigFileDto> = serde_json::from_str(&body).expect("list body");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, name);
        assert_eq!(files[0].names, vec!["sports".to_string()]);

        let updated = SPORTS.replace("\"Sports\"", "\"News\"");
        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            &format!("/config/mapping-files/{name}"),
            Some(save_body(&updated, &hash_of_text(SPORTS))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(setup.read(name), updated.as_bytes());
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
        let error: ConfigFileErrorDto = serde_json::from_str(&body).expect("error body");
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
        let error: ConfigFileErrorDto = serde_json::from_str(&body).expect("error body");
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
        let files: Vec<ConfigFileDto> = serde_json::from_str(&body).expect("list body");
        assert_eq!(files[0].names, vec!["${env:TULIPROX_MF_LISTED_ID}".to_string()]);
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
        let files: Vec<ConfigFileDto> = serde_json::from_str(&body).expect("list body");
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

    const TEST_SOURCES: &str = "inputs:\n  - name: demo\n    type: m3u\n    url: http://provider.example/list.m3u\n  - name: empty\n    type: m3u\n    url: http://provider.example/empty.m3u\nsources: []\n";

    const TEST_MAPPING_PREVIEW: &str = "mappings:\n  mapping:\n    - id: sports\n      mapper:\n        - filter: 'Name ~ \"Alpha\"'\n          script: |\n            @Name = \"Alpha HD\"\n            @Group = \"Sports\"\n        - filter: 'Name ~ \"Beta\"'\n          script: |\n            add_favourite(\"Favourites\")\n        - filter: 'Name ~ \"Gamma\"'\n          script: |\n            @Name = @Name\n";

    fn test_channel(id: &str, name: &str) -> shared::model::PlaylistItem {
        use shared::{
            model::{PlaylistItem, PlaylistItemHeader, PlaylistItemType, XtreamCluster},
            utils::Internable as _,
        };
        PlaylistItem {
            header: PlaylistItemHeader {
                id: id.intern(),
                input_stream_id: id.intern(),
                name: name.intern(),
                group: "News".intern(),
                url: format!("http://provider.example/secret-token/{id}.m3u8").intern(),
                input_name: "demo".intern(),
                xtream_cluster: XtreamCluster::Live,
                item_type: PlaylistItemType::Live,
                ..PlaylistItemHeader::default()
            },
        }
    }

    async fn setup_with_stored_playlist(file_text: &str) -> Setup {
        use shared::{
            model::{PlaylistGroup, XtreamCluster},
            utils::Internable as _,
        };
        let setup = setup(&[("a.yml", file_text)], TEST_SOURCES, false);
        let dto: shared::model::SourcesConfigDto =
            shared::utils::yaml_from_str(TEST_SOURCES).expect("live sources dto");
        let sources = tuliprox_core::model::SourcesConfig::try_from(&dto).expect("live sources");
        setup.app_state.app_config.sources.store(Arc::new(sources));
        let storage_dir = setup.root().join("storage");
        let storage_path = tuliprox_repository::get_input_storage_path("demo", storage_dir.to_string_lossy().as_ref())
            .await
            .expect("storage path");
        let file = tuliprox_repository::get_input_m3u_playlist_file_path(&storage_path, &"demo".intern());
        let groups = vec![PlaylistGroup {
            id: 1,
            title: "News".intern(),
            channels: vec![
                test_channel("ch-a", "Alpha"),
                test_channel("ch-b", "Beta"),
                test_channel("ch-d", "Delta"),
                test_channel("ch-g", "Gamma"),
            ],
            xtream_cluster: XtreamCluster::Live,
        }];
        tuliprox_repository::persist_input_m3u_playlist(&setup.app_state.app_config, &file, &groups)
            .await
            .expect("persist stored playlist");
        setup
    }

    fn test_body(text: &str, mapping_id: &str, input_name: &str) -> serde_json::Value {
        serde_json::json!({ "name": "a.yml", "text": text, "mapping_id": mapping_id, "input_name": input_name })
    }

    async fn call_test(setup: &Setup, body: serde_json::Value) -> (StatusCode, String) {
        call(setup.router.clone(), Method::POST, "/config/mapping-files/test", Some(body)).await
    }

    fn channel_named<'a>(result: &'a MappingTestResultDto, name: &str) -> &'a MappingTestChannelDto {
        result.channels.iter().find(|channel| channel.name == name).expect("channel in result")
    }

    #[tokio::test]
    async fn test_run_shows_changes_added_and_matched_unchanged_without_writing() {
        let setup = setup_with_stored_playlist(SPORTS).await;
        let live_before = setup.app_state.app_config.sources.load();

        let (status, body) = call_test(&setup, test_body(TEST_MAPPING_PREVIEW, "sports", "demo")).await;

        assert_eq!(status, StatusCode::OK, "body: {body}");
        let result: MappingTestResultDto = serde_json::from_str(&body).expect("test result body");
        assert_eq!(result.inspected, 4);
        assert!(!result.stopped_early);
        assert_eq!(result.channels.len(), 3);
        let alpha = channel_named(&result, "Alpha");
        assert_eq!(alpha.group, "News");
        assert_eq!(alpha.matched_rules, 1);
        assert_eq!(alpha.changed_fields.len(), 2);
        let name_change = alpha.changed_fields.iter().find(|field| field.field == "name").expect("name change");
        assert_eq!((name_change.old_value.as_str(), name_change.new_value.as_str()), ("Alpha", "Alpha HD"));
        let group_change = alpha.changed_fields.iter().find(|field| field.field == "group").expect("group change");
        assert_eq!((group_change.old_value.as_str(), group_change.new_value.as_str()), ("News", "Sports"));
        let beta = channel_named(&result, "Beta");
        assert_eq!(beta.added_channels.len(), 1);
        assert_eq!(beta.added_channels[0].name, "Beta");
        assert_eq!(beta.added_channels[0].group, "Favourites");
        let gamma = channel_named(&result, "Gamma");
        assert_eq!(gamma.matched_rules, 1);
        assert!(gamma.changed_fields.is_empty(), "a matched channel without a change stays listed");
        assert!(!body.contains("provider.example"), "stream urls must not reach the answer: {body}");
        assert!(!body.contains("secret-token"), "stream urls must not reach the answer: {body}");
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes(), "the file on disk stays unchanged");
        let live_after = setup.app_state.app_config.sources.load();
        assert!(Arc::ptr_eq(&live_before, &live_after), "the live config stays unchanged");
    }

    #[tokio::test]
    async fn test_run_errors_match_the_check_answers() {
        let setup = setup_with_stored_playlist(SPORTS).await;
        let invalid = SPORTS.replace("@Group = \"Sports\"", "@Group =");

        let (status, body) = call_test(&setup, test_body(&invalid, "sports", "demo")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        let error: ConfigFileErrorDto = serde_json::from_str(&body).expect("error body");
        assert_eq!(error.file.as_deref(), Some("a.yml"));
        assert_eq!(error.line, Some(1));
        assert_eq!(error.column, Some(9));
        assert!(error.in_script);

        let (status, body) = call_test(&setup, test_body(TEST_MAPPING_PREVIEW, "nope", "demo")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert!(body.contains("unknown mapping 'nope'"), "body: {body}");

        let (status, body) = call_test(&setup, test_body(TEST_MAPPING_PREVIEW, "sports", "nope")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "body: {body}");
        assert!(body.contains("unknown input 'nope'"), "body: {body}");

        let (status, body) = call_test(&setup, test_body(TEST_MAPPING_PREVIEW, "sports", "empty")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert!(body.contains("has no stored playlist"), "body: {body}");
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());
    }

    #[tokio::test]
    async fn test_run_search_is_case_insensitive_and_limit_clamps_to_the_bounds() {
        let setup = setup_with_stored_playlist(SPORTS).await;

        let mut searched = test_body(TEST_MAPPING_PREVIEW, "sports", "demo");
        searched["search"] = serde_json::json!("ALPHA");
        let (status, body) = call_test(&setup, searched).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let result: MappingTestResultDto = serde_json::from_str(&body).expect("test result body");
        assert_eq!(result.channels.len(), 1);
        assert_eq!(result.channels[0].name, "Alpha");

        let mut limited = test_body(TEST_MAPPING_PREVIEW, "sports", "demo");
        limited["limit"] = serde_json::json!(1);
        let (status, body) = call_test(&setup, limited).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let result: MappingTestResultDto = serde_json::from_str(&body).expect("test result body");
        assert_eq!(result.channels.len(), 1);
        assert!(result.stopped_early);

        let mut zero = test_body(TEST_MAPPING_PREVIEW, "sports", "demo");
        zero["limit"] = serde_json::json!(0);
        let (status, body) = call_test(&setup, zero).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let result: MappingTestResultDto = serde_json::from_str(&body).expect("test result body");
        assert_eq!(result.channels.len(), 1, "a limit of 0 clamps to 1");
    }

    #[tokio::test]
    async fn test_run_never_returns_env_values_or_stream_urls() {
        std::env::set_var("TULIPROX_TEST_RUN_SECRET", "env-secret-value");
        let setup = setup_with_stored_playlist(SPORTS).await;
        let preview = "mappings:\n  mapping:\n    - id: sports\n      mapper:\n        - filter: 'Name ~ \"Alpha\"'\n          script: |\n            @Group = \"${env:TULIPROX_TEST_RUN_SECRET}\"\n        - filter: 'Name ~ \"Delta\"'\n          script: |\n            @Url = \"http://other.example/changed?token=zzz\"\n";

        let (status, body) = call_test(&setup, test_body(preview, "sports", "demo")).await;

        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert!(!body.contains("env-secret-value"), "env value leaked: {body}");
        assert!(!body.contains("other.example"), "changed url leaked: {body}");
        assert!(!body.contains("provider.example"), "stored url leaked: {body}");
        assert!(body.contains("${env:TULIPROX_TEST_RUN_SECRET}"), "body: {body}");
        let result: MappingTestResultDto = serde_json::from_str(&body).expect("test result body");
        let delta = channel_named(&result, "Delta");
        let url_change = delta.changed_fields.iter().find(|field| field.field == "url").expect("url change");
        assert!(url_change.old_value.is_empty() && url_change.new_value.is_empty());
        std::env::remove_var("TULIPROX_TEST_RUN_SECRET");
    }

    #[test]
    fn a_stream_url_that_starts_an_env_value_leaves_no_rest_behind() {
        std::env::set_var("TULIPROX_TEST_FULL_URL", "https://provider.example/live/1?token=private");
        std::env::set_var("TULIPROX_TEST_SHORT", "env");
        let urls = ["https://provider.example/live/1".to_string()];
        let texts = ["${env:TULIPROX_TEST_FULL_URL} ${env:TULIPROX_TEST_SHORT}".to_string()];

        let cleaned = |text: &str| super::clean_test_text(text, &urls, &texts);

        assert_eq!(cleaned("https://provider.example/live/1?token=private"), "${env:TULIPROX_TEST_FULL_URL}");
        assert_eq!(cleaned("a https://provider.example/live/1 b"), "a  b");
        std::env::remove_var("TULIPROX_TEST_FULL_URL");
        std::env::remove_var("TULIPROX_TEST_SHORT");
    }

    #[tokio::test]
    async fn test_run_second_run_gets_429_and_the_guard_is_free_after_an_error() {
        let setup = setup_with_stored_playlist(SPORTS).await;
        let held = setup
            .app_state
            .app_config
            .file_locks
            .try_write_lock_str(MAPPING_TEST_RUN_LOCK_KEY)
            .await
            .expect("hold the test run guard");

        let (status, body) = call_test(&setup, test_body(TEST_MAPPING_PREVIEW, "sports", "demo")).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "body: {body}");
        assert!(body.contains("already running"), "body: {body}");
        drop(held);

        let invalid = SPORTS.replace("@Group = \"Sports\"", "@Group =");
        let (status, _) = call_test(&setup, test_body(&invalid, "sports", "demo")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, body) = call_test(&setup, test_body(TEST_MAPPING_PREVIEW, "sports", "demo")).await;
        assert_eq!(status, StatusCode::OK, "the guard is free after an error: {body}");
    }

    #[tokio::test]
    async fn test_run_resolves_an_env_reference_as_mapping_id() {
        std::env::set_var("TULIPROX_TEST_RUN_MAPPING_ID", "sports");
        let setup = setup_with_stored_playlist(SPORTS).await;
        let text = TEST_MAPPING_PREVIEW.replace("id: sports", "id: \"${env:TULIPROX_TEST_RUN_MAPPING_ID}\"");

        let (status, body) = call_test(&setup, test_body(&text, "${env:TULIPROX_TEST_RUN_MAPPING_ID}", "demo")).await;

        assert_eq!(status, StatusCode::OK, "body: {body}");
        let result: MappingTestResultDto = serde_json::from_str(&body).expect("test result body");
        assert_eq!(result.channels.len(), 3);
        std::env::remove_var("TULIPROX_TEST_RUN_MAPPING_ID");
    }

    #[tokio::test]
    async fn test_run_never_returns_a_stream_address_copied_into_another_field() {
        let setup = setup_with_stored_playlist(SPORTS).await;
        let preview = "mappings:\n  mapping:\n    - id: sports\n      mapper:\n        - filter: 'Name ~ \"Alpha\"'\n          script: |\n            @Group = @Url\n        - filter: 'Name ~ \"Delta\"'\n          script: |\n            @Name = @Url\n";

        let (status, body) = call_test(&setup, test_body(preview, "sports", "demo")).await;

        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert!(!body.contains("provider.example"), "stream url leaked: {body}");
        assert!(!body.contains("secret-token"), "stream url leaked: {body}");
        let result: MappingTestResultDto = serde_json::from_str(&body).expect("test result body");
        let alpha = channel_named(&result, "Alpha");
        let group_change = alpha.changed_fields.iter().find(|field| field.field == "group").expect("group change");
        assert_eq!(group_change.new_value, "");
        assert_eq!(group_change.old_value, "News");
        let delta = channel_named(&result, "Delta");
        let name_change = delta.changed_fields.iter().find(|field| field.field == "name").expect("name change");
        assert_eq!(name_change.new_value, "");
        assert_eq!(name_change.old_value, "Delta");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_guard_stays_held_while_its_blocking_work_outlives_the_request() {
        use std::{sync::mpsc, time::Duration as StdDuration};
        let setup = setup_with_stored_playlist(SPORTS).await;
        // The fifo lives outside the config directory, so no reload watcher reads it;
        // only the blocking validation opens it.
        let fifo_dir = tempfile::tempdir().expect("fifo tempdir");
        let template_path = fifo_dir.path().join("source.yml");
        let status = std::process::Command::new("mkfifo").arg(&template_path).status().expect("run mkfifo");
        assert!(status.success(), "mkfifo failed");
        let mut paths = (**setup.app_state.app_config.paths.load()).clone();
        paths.sources_file_path = template_path.to_string_lossy().into_owned();
        setup.app_state.app_config.paths.store(Arc::new(paths));

        let (opened_tx, opened_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let fifo_path = template_path.clone();
        let writer = std::thread::spawn(move || {
            // The validation reads the sources file more than once; serve every open
            // with the real content until the test stops the loop. The first read
            // stays blocked until released.
            use std::io::Write as _;
            let mut opened_tx = Some(opened_tx);
            loop {
                let mut file =
                    std::fs::OpenOptions::new().write(true).open(&fifo_path).expect("open the fifo for writing");
                if let Some(tx) = opened_tx.take() {
                    let _ = tx.send(());
                    let _ = release_rx.recv();
                }
                let _ = file.write_all(TEST_SOURCES.as_bytes());
                drop(file);
                if stop_rx.try_recv().is_ok() {
                    break;
                }
            }
        });

        let router = setup.router.clone();
        let body = test_body(TEST_MAPPING_PREVIEW, "sports", "demo");
        let request =
            tokio::spawn(async move { call(router, Method::POST, "/config/mapping-files/test", Some(body)).await });

        // The blocking validation reads the sources file; it stays blocked on the fifo.
        tokio::time::timeout(StdDuration::from_secs(15), opened_rx)
            .await
            .expect("the validation reached the sources fifo")
            .expect("the writer signals the fifo open");

        request.abort();
        let _ = request.await;

        let held = setup.app_state.app_config.file_locks.try_write_lock_str(MAPPING_TEST_RUN_LOCK_KEY).await;
        assert!(held.is_err(), "the guard must stay held while the blocking validation still runs");

        let _ = release_tx.send(());

        let deadline = std::time::Instant::now() + StdDuration::from_secs(15);
        loop {
            if let Ok(guard) = setup.app_state.app_config.file_locks.try_write_lock_str(MAPPING_TEST_RUN_LOCK_KEY).await
            {
                drop(guard);
                break;
            }
            assert!(std::time::Instant::now() < deadline, "the guard never became free");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // The writer thread stays parked on the fifo; the test process ends it.
        drop(writer);
        drop(stop_tx);
    }

    async fn call_changes(setup: &Setup, body: serde_json::Value) -> (StatusCode, String) {
        call(setup.router.clone(), Method::POST, "/config/mapping-files/changes", Some(body)).await
    }

    #[tokio::test]
    async fn changes_create_adds_file_in_existing_subdir_and_reloads() {
        let sources = "inputs:\n  - name: demo\n    type: m3u\n    url: http://provider.example/test.m3u\nsources:\n  - inputs: [demo]\n    targets:\n      - name: Main\n        output:\n          - type: m3u\n        mapping:\n          - sports\n          - news\n";
        let setup = setup(&[("a.yml", SPORTS)], sources, false);
        ConfigFile::load_sources(&setup.app_state).await.expect("load sources");
        std::fs::create_dir_all(setup.file("mappings.d/sub")).expect("create subdir");
        let news = "mappings:\n  mapping:\n    - id: news\n";

        let (status, body) = call_changes(
            &setup,
            serde_json::json!({
                "changes": [
                    { "op": "create", "name": "sub/20_news.yml", "text": news }
                ],
                "dry_run": false
            }),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "body: {body}");
        let files: Vec<ConfigFileDto> = serde_json::from_str(&body).expect("list body");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].name, "sub/20_news.yml");
        assert_eq!(files[0].text, news);
        assert_eq!(files[0].hash, hash_of_text(news));
        assert_eq!(files[0].names, vec!["news".to_string()]);
        assert_eq!(files[1].name, "a.yml");
        assert_eq!(setup.read("mappings.d/sub/20_news.yml"), news.as_bytes());
        let live_sources = setup.app_state.app_config.sources.load();
        let target_mapping = live_sources.sources[0].targets[0].mapping.load();
        assert!(target_mapping.as_ref().is_some_and(|m| m.all.iter().any(|mapping| mapping.id == "news")));

        let (status, body) = call_changes(
            &setup,
            serde_json::json!({
                "changes": [{ "op": "create", "name": "missing/30_other.yml", "text": news }]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert!(!setup.file("mappings.d/missing").exists(), "subdirs must not be created");
    }

    #[tokio::test]
    async fn changes_rename_updates_merge_order_and_backs_up() {
        let beta = "mappings:\n  mapping:\n    - id: beta\n";
        let setup = setup(&[("a.yml", SPORTS), ("b.yml", beta)], EMPTY_SOURCES, false);

        let (status, body) = call_changes(
            &setup,
            serde_json::json!({
                "changes": [{ "op": "rename", "name": "b.yml", "to": "05_b.yml", "hash": hash_of_text(beta) }]
            }),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "body: {body}");
        let files: Vec<ConfigFileDto> = serde_json::from_str(&body).expect("list body");
        let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, vec!["05_b.yml", "a.yml"]);
        assert!(!setup.file("mappings.d/b.yml").exists());
        assert_eq!(setup.read("mappings.d/05_b.yml"), beta.as_bytes());
        let backups: Vec<_> = std::fs::read_dir(setup.file("backup")).expect("backup dir").collect();
        assert_eq!(backups.len(), 1);
    }

    #[tokio::test]
    async fn changes_delete_removes_file_and_last_file_is_refused() {
        let beta = "mappings:\n  mapping:\n    - id: beta\n";
        let setup = setup(&[("a.yml", SPORTS), ("b.yml", beta)], EMPTY_SOURCES, false);

        let (status, body) = call_changes(
            &setup,
            serde_json::json!({
                "changes": [
                    { "op": "delete", "name": "a.yml", "hash": hash_of_text(SPORTS) },
                    { "op": "delete", "name": "b.yml", "hash": hash_of_text(beta) }
                ]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert!(body.contains("last remaining"), "body: {body}");
        assert!(setup.file("mappings.d/a.yml").exists() && setup.file("mappings.d/b.yml").exists());

        let (status, body) = call_changes(
            &setup,
            serde_json::json!({
                "changes": [{ "op": "delete", "name": "b.yml", "hash": hash_of_text(beta) }]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let files: Vec<ConfigFileDto> = serde_json::from_str(&body).expect("list body");
        assert_eq!(files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), vec!["a.yml"]);
        assert!(!setup.file("mappings.d/b.yml").exists());

        let (status, body) = call_changes(
            &setup,
            serde_json::json!({
                "changes": [{ "op": "delete", "name": "a.yml", "hash": hash_of_text(SPORTS) }]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert!(setup.file("mappings.d/a.yml").exists());
    }

    #[tokio::test]
    async fn changes_move_id_between_two_files_is_allowed() {
        let other = "mappings:\n  mapping:\n    - id: news\n";
        let setup = setup(&[("a.yml", SPORTS), ("b.yml", other)], SOURCES_USING_SPORTS, false);
        let a_without_sports = "mappings:\n  mapping: []\n";
        let b_with_sports = "mappings:\n  mapping:\n    - id: news\n    - id: sports\n";

        let (status, body) = call_changes(
            &setup,
            serde_json::json!({
                "changes": [
                    { "op": "save", "name": "a.yml", "text": a_without_sports, "hash": hash_of_text(SPORTS) },
                    { "op": "save", "name": "b.yml", "text": b_with_sports, "hash": hash_of_text(other) }
                ]
            }),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(setup.read("mappings.d/a.yml"), a_without_sports.as_bytes());
        assert_eq!(setup.read("mappings.d/b.yml"), b_with_sports.as_bytes());

        let (status, body) = call_changes(
            &setup,
            serde_json::json!({
                "changes": [
                    { "op": "create", "name": "c.yml", "text": SPORTS },
                    { "op": "delete", "name": "b.yml", "hash": hash_of_text(b_with_sports) }
                ]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(setup.read("mappings.d/c.yml"), SPORTS.as_bytes());
        assert!(!setup.file("mappings.d/b.yml").exists());
    }

    #[tokio::test]
    async fn changes_deleting_a_used_id_is_refused() {
        let other = "mappings:\n  mapping:\n    - id: news\n";
        let setup = setup(&[("a.yml", SPORTS), ("b.yml", other)], SOURCES_USING_SPORTS, false);

        let (status, body) = call_changes(
            &setup,
            serde_json::json!({
                "changes": [{ "op": "delete", "name": "a.yml", "hash": hash_of_text(SPORTS) }]
            }),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        let error: ConfigFileErrorDto = serde_json::from_str(&body).expect("error body");
        assert!(error.error.contains("sports"), "body: {body}");
        assert!(error.error.contains("Main"), "body: {body}");
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());
    }

    #[tokio::test]
    async fn changes_invalid_names_limits_and_duplicates_are_refused() {
        let other = "mappings:\n  mapping:\n    - id: news\n";
        let setup = setup(&[("a.yml", SPORTS), ("b.yml", other)], EMPTY_SOURCES, false);
        let sub = "s".repeat(60);
        std::fs::create_dir(setup.file("mappings.d").join(&sub)).expect("create subdir");
        let too_long = format!("{sub}/{}.yml", "x".repeat(136));
        let too_long_last_part = format!("{}.yml", "x".repeat(137));
        let invalid_names = [
            "",
            "/a.yml",
            "a.yml/",
            "sub//c.yml",
            ".hidden.yml",
            "sub/.hidden.yml",
            "./c.yml",
            "../c.yml",
            "sub/../c.yml",
            "a\\b.yml",
            "c.txt",
            "c.YML",
            too_long.as_str(),
            too_long_last_part.as_str(),
        ];
        for bad in invalid_names {
            let (status, body) = call_changes(
                &setup,
                serde_json::json!({ "changes": [{ "op": "create", "name": bad, "text": other }] }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "bad name '{bad}': {body}");
        }

        let max_len = format!("{sub}/{}.yml", "x".repeat(135));
        assert_eq!(max_len.len(), 200);
        let (status, body) = call_changes(
            &setup,
            serde_json::json!({ "changes": [{ "op": "create", "name": max_len, "text": other }], "dry_run": true }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "200-byte name should pass: {body}");

        for bad_body in [
            serde_json::json!({ "changes": [] }),
            serde_json::json!({ "changes": (0..51).map(|i| serde_json::json!({ "op": "create", "name": format!("f{i}.yml"), "text": other })).collect::<Vec<_>>() }),
            serde_json::json!({ "changes": [
                { "op": "save", "name": "a.yml", "text": SPORTS, "hash": hash_of_text(SPORTS) },
                { "op": "save", "name": "a.yml", "text": other, "hash": hash_of_text(SPORTS) }
            ] }),
            serde_json::json!({ "changes": [
                { "op": "save", "name": "a.yml", "text": SPORTS, "hash": hash_of_text(SPORTS) },
                { "op": "delete", "name": "a.yml", "hash": hash_of_text(SPORTS) }
            ] }),
            serde_json::json!({ "changes": [
                { "op": "rename", "name": "a.yml", "to": "a.yml", "hash": hash_of_text(SPORTS) }
            ] }),
            serde_json::json!({ "changes": [
                { "op": "create", "name": "c.yml", "text": other },
                { "op": "create", "name": "C.yml", "text": other }
            ] }),
        ] {
            let (status, resp) = call_changes(&setup, bad_body.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "request {bad_body}: {resp}");
        }
    }

    #[tokio::test]
    async fn changes_case_only_collision_conflicts_and_leaves_files_untouched() {
        let other = "mappings:\n  mapping:\n    - id: news\n";
        let setup = setup(&[("a.yml", SPORTS), ("b.yml", other)], EMPTY_SOURCES, false);

        for req in [
            serde_json::json!({ "changes": [{ "op": "create", "name": "A.yml", "text": other }] }),
            serde_json::json!({ "changes": [{ "op": "rename", "name": "b.yml", "to": "A.yml", "hash": hash_of_text(other) }] }),
            serde_json::json!({ "changes": [{ "op": "rename", "name": "a.yml", "to": "A.yml", "hash": hash_of_text(SPORTS) }] }),
        ] {
            let (status, body) = call_changes(&setup, req.clone()).await;
            assert_eq!(status, StatusCode::CONFLICT, "req {req}: {body}");
        }
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());
        assert_eq!(setup.read("mappings.d/b.yml"), other.as_bytes());
    }

    #[tokio::test]
    async fn changes_hash_conflict_of_second_file_leaves_first_untouched() {
        let other = "mappings:\n  mapping:\n    - id: news\n";
        let setup = setup(&[("a.yml", SPORTS), ("b.yml", other)], EMPTY_SOURCES, false);
        let updated_a = SPORTS.replace("\"Sports\"", "\"Updated\"");
        let updated_b = other.replace("news", "movies");

        let (status, body) = call_changes(
            &setup,
            serde_json::json!({
                "changes": [
                    { "op": "save", "name": "a.yml", "text": updated_a, "hash": hash_of_text(SPORTS) },
                    { "op": "save", "name": "b.yml", "text": updated_b, "hash": hash_of_text("stale") }
                ]
            }),
        )
        .await;

        assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
        let error: ConfigFileErrorDto = serde_json::from_str(&body).expect("error body");
        assert_eq!(error.file.as_deref(), Some("b.yml"));
        assert_eq!(error.hash.as_deref(), Some(hash_of_text(other).as_str()));
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());
        assert_eq!(setup.read("mappings.d/b.yml"), other.as_bytes());
        assert!(!setup.file("backup").exists());
    }

    #[tokio::test]
    async fn changes_failing_reload_restores_all_files_including_deleted() {
        use tuliprox_core::model::NamedProxyConfig;
        let b_text = "mappings:\n  mapping:\n    - id: beta\n";
        let d_text = "mappings:\n  mapping:\n    - id: delta\n";
        let setup = setup(&[("a.yml", SPORTS), ("b.yml", b_text), ("d.yml", d_text)], EMPTY_SOURCES, false);
        let dup = || NamedProxyConfig {
            name: "dup".into(),
            direct: true,
            proxy: None,
            providers: Vec::new(),
            inputs: Vec::new(),
            aliases: Vec::new(),
        };
        let mut config = (*setup.app_state.app_config.config.load_full()).clone();
        config.proxies = vec![dup(), dup()];
        setup.app_state.app_config.config.store(Arc::new(config));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(setup.file("mappings.d/a.yml"), std::fs::Permissions::from_mode(0o640))
                .expect("set mode a");
            std::fs::set_permissions(setup.file("mappings.d/d.yml"), std::fs::Permissions::from_mode(0o640))
                .expect("set mode d");
        }

        let new_c = "mappings:\n  mapping:\n    - id: gamma\n";
        let updated_a = "mappings:\n  templates:\n    - name: sports_group\n      value: Sports\n  mapping:\n    - id: sports\n      mapper:\n        - filter: 'Name ~ \".*\"'\n          script: |\n            @Group = \"News\"\n";
        let (status, body) = call_changes(
            &setup,
            serde_json::json!({
                "changes": [
                    { "op": "create", "name": "c.yml", "text": new_c },
                    { "op": "save", "name": "a.yml", "text": updated_a, "hash": hash_of_text(SPORTS) },
                    { "op": "rename", "name": "b.yml", "to": "05_b.yml", "hash": hash_of_text(b_text) },
                    { "op": "delete", "name": "d.yml", "hash": hash_of_text(d_text) }
                ]
            }),
        )
        .await;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "body: {body}");
        assert!(body.contains("restored"), "body: {body}");
        assert!(!setup.file("mappings.d/c.yml").exists(), "created file must be removed");
        assert!(!setup.file("mappings.d/05_b.yml").exists(), "renamed file must be moved back");
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());
        assert_eq!(setup.read("mappings.d/b.yml"), b_text.as_bytes());
        assert_eq!(setup.read("mappings.d/d.yml"), d_text.as_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(std::fs::metadata(setup.file("mappings.d/a.yml")).unwrap().permissions().mode() & 0o777, 0o640);
            assert_eq!(std::fs::metadata(setup.file("mappings.d/d.yml")).unwrap().permissions().mode() & 0o777, 0o640);
        }
    }

    #[tokio::test]
    async fn changes_dry_run_validates_and_returns_projected_list_without_writing() {
        let b_text = "mappings:\n  mapping:\n    - id: beta\n";
        let d_text = "mappings:\n  mapping:\n    - id: delta\n";
        let setup = setup(&[("a.yml", SPORTS), ("b.yml", b_text), ("d.yml", d_text)], EMPTY_SOURCES, false);
        let updated_a = SPORTS.replace("\"Sports\"", "\"News\"");
        let new_c = "mappings:\n  mapping:\n    - id: gamma\n";
        let mut events = setup.app_state.event_manager.get_event_channel();

        let (status, body) = call_changes(
            &setup,
            serde_json::json!({
                "changes": [
                    { "op": "create", "name": "c.yml", "text": new_c },
                    { "op": "save", "name": "a.yml", "text": updated_a, "hash": hash_of_text(SPORTS) },
                    { "op": "rename", "name": "b.yml", "to": "05_b.yml", "hash": hash_of_text(b_text) },
                    { "op": "delete", "name": "d.yml", "hash": hash_of_text(d_text) }
                ],
                "dry_run": true
            }),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "body: {body}");
        let files: Vec<ConfigFileDto> = serde_json::from_str(&body).expect("list body");
        assert_eq!(files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), vec!["05_b.yml", "a.yml", "c.yml"]);
        assert_eq!(files[1].text, updated_a);
        assert_eq!(files[1].hash, hash_of_text(&updated_a));
        assert!(!setup.file("mappings.d/c.yml").exists());
        assert!(!setup.file("mappings.d/05_b.yml").exists());
        assert_eq!(setup.read("mappings.d/a.yml"), SPORTS.as_bytes());
        assert_eq!(setup.read("mappings.d/b.yml"), b_text.as_bytes());
        assert_eq!(setup.read("mappings.d/d.yml"), d_text.as_bytes());
        assert!(!setup.file("backup").exists());
        assert!(events.try_recv().is_err(), "dry run must not emit events");
    }

    #[tokio::test]
    async fn changes_single_file_path_refuses_create_rename_delete_but_allows_save() {
        let setup = setup(&[("mapping.yml", SPORTS)], EMPTY_SOURCES, true);
        let extra = "mappings:\n  mapping:\n    - id: news\n";

        for req in [
            serde_json::json!({ "changes": [{ "op": "create", "name": "other.yml", "text": extra }] }),
            serde_json::json!({ "changes": [{ "op": "rename", "name": "mapping.yml", "to": "other.yml", "hash": hash_of_text(SPORTS) }] }),
            serde_json::json!({ "changes": [{ "op": "delete", "name": "mapping.yml", "hash": hash_of_text(SPORTS) }] }),
        ] {
            let (status, body) = call_changes(&setup, req.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "req {req}: {body}");
            assert!(body.contains("directory"), "body: {body}");
        }

        let updated = SPORTS.replace("\"Sports\"", "\"News\"");
        let (status, body) = call_changes(
            &setup,
            serde_json::json!({
                "changes": [{ "op": "save", "name": "mapping.yml", "text": updated, "hash": hash_of_text(SPORTS) }]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(setup.read("mapping.yml"), updated.as_bytes());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn changes_symlinks_cannot_be_renamed_or_deleted() {
        let other = "mappings:\n  mapping:\n    - id: news\n";
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);
        std::fs::create_dir(setup.file("mappings.d/.data")).expect("create data dir");
        std::fs::write(setup.file("mappings.d/.data/target.yml"), other).expect("write target");
        std::os::unix::fs::symlink(".data/target.yml", setup.file("mappings.d/link.yml")).expect("create symlink");

        let (status, body) = call_changes(
            &setup,
            serde_json::json!({
                "changes": [{ "op": "rename", "name": "link.yml", "to": "moved.yml", "hash": hash_of_text(other) }]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert!(body.contains("symlink"), "body: {body}");

        let (status, body) = call_changes(
            &setup,
            serde_json::json!({
                "changes": [{ "op": "delete", "name": "link.yml", "hash": hash_of_text(other) }]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert!(body.contains("symlink"), "body: {body}");
        assert!(setup.file("mappings.d/link.yml").is_symlink());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_new_file_behind_a_linked_directory_is_refused() {
        let setup = setup(&[("a.yml", SPORTS)], EMPTY_SOURCES, false);
        std::fs::create_dir_all(setup.file("mappings.d/.data/sub")).expect("dir");
        std::os::unix::fs::symlink(".data", setup.file("mappings.d/visible")).expect("link");
        for name in ["visible/new.yml", "visible/sub/new.yml"] {
            let change = serde_json::json!({ "op": "create", "name": name, "text": "mappings:\n  mapping: []\n" });
            let (status, body) = call_changes(&setup, serde_json::json!({ "changes": [change] })).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
            assert!(body.contains("symlink"), "body: {body}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_file_with_a_link_to_it_can_not_be_renamed_or_deleted() {
        let beta = "mappings:\n  mapping:\n    - id: beta\n";
        let setup = setup(&[("a.yml", SPORTS), ("b.yml", beta)], EMPTY_SOURCES, false);
        std::os::unix::fs::symlink(setup.file("mappings.d/b.yml"), setup.file("mappings.d/link.yml")).expect("link");
        for change in [
            serde_json::json!({ "op": "rename", "name": "b.yml", "to": "c.yml", "hash": hash_of_text(beta) }),
            serde_json::json!({ "op": "delete", "name": "b.yml", "hash": hash_of_text(beta) }),
        ] {
            let (status, body) = call_changes(&setup, serde_json::json!({ "changes": [change] })).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
            assert!(body.contains("link.yml"), "body: {body}");
            assert_eq!(setup.read("mappings.d/b.yml"), beta.as_bytes());
        }
    }

    #[tokio::test]
    async fn changes_emits_only_one_reload_event() {
        let b_text = "mappings:\n  mapping:\n    - id: beta\n";
        let d_text = "mappings:\n  mapping:\n    - id: delta\n";
        let setup = setup(&[("a.yml", SPORTS), ("b.yml", b_text), ("d.yml", d_text)], EMPTY_SOURCES, false);
        let mut events = setup.app_state.event_manager.get_event_channel();

        let (status, body) = call_changes(
            &setup,
            serde_json::json!({
                "changes": [
                    { "op": "create", "name": "c.yml", "text": "mappings:\n  mapping:\n    - id: gamma\n" },
                    { "op": "save", "name": "a.yml", "text": SPORTS.replace("\"Sports\"", "\"News\""), "hash": hash_of_text(SPORTS) },
                    { "op": "rename", "name": "b.yml", "to": "05_b.yml", "hash": hash_of_text(b_text) },
                    { "op": "delete", "name": "d.yml", "hash": hash_of_text(d_text) }
                ]
            }),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "body: {body}");
        let mut received = Vec::new();
        while let Ok(event) = events.try_recv() {
            received.push(event);
        }
        assert_eq!(received.len(), 1, "expected exactly 1 reload event, got {received:?}");
        assert!(matches!(
            received[0],
            crate::api::model::EventMessage::ConfigChange(shared::model::ConfigType::Mapping)
        ));
    }
}
