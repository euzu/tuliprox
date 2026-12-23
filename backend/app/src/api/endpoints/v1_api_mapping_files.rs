use super::v1_api_config_files::{
    file_for_path_in_message, read_sources_dto, register_config_files, register_config_files_with_permissions,
    validation_error, yaml_error_position, ConfigFileKind, ValidationError,
};
pub(crate) use super::v1_api_config_files::{redact_env_values, related_texts};
#[cfg(test)]
pub(crate) use crate::api::config_file::ConfigFile;
pub(crate) use crate::api::model::AppState;
#[cfg(test)]
pub(crate) use axum::http::StatusCode;
use axum::Router;
#[cfg(test)]
pub(crate) use shared::model::{MappingFileCheckResultDto, MappingFileDto, MappingFileErrorDto, MappingFileSavedDto};
use shared::{
    foundation::{MapperParsePosition, MapperScript},
    model::{HdHomeRunDeviceOverview, MappingsDto, PatternTemplate, Prepare, SourcesConfigDto},
};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};
use tuliprox_core::model::CompiledMappings;

#[cfg(test)]
const MAX_MAPPING_FILE_TEXT_BYTES: usize = super::v1_api_config_files::MAX_CONFIG_FILE_TEXT_BYTES;

pub(crate) struct MappingValidationInput {
    /// Name, path and text (with the replacement applied) of every file.
    pub(crate) files: Vec<(String, PathBuf, String)>,
    pub(crate) replaced_name: String,
    pub(crate) replaced_previous_text: Option<String>,
    /// Ids of the mappings compiled into the live targets. Used when the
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
    let mut parsed: Vec<(String, PathBuf, MappingsDto)> = Vec::with_capacity(input.files.len());
    for (name, path, text) in &input.files {
        match tuliprox_core::utils::parse_mappings_text(text, true) {
            Ok(dto) => parsed.push((name.clone(), path.clone(), dto)),
            Err(err) => {
                let (line, column) = yaml_error_position::<MappingsDto>(text);
                // The parser quotes the text around an error. Only the edited text may come back.
                let message = if name == &input.replaced_name {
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
    CompiledMappings::try_from(&prepared_merged).map_err(|err| {
        let message = err.to_string();
        let file = mapping_compile_file(&message, &parsed);
        validation_error(message, file)
    })?;

    check_removed_ids(input, &parsed, &merged, &target_usage)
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
) -> Result<(), ValidationError> {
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

pub fn v1_api_mapping_files_register(router: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    register_config_files(ConfigFileKind::Mapping, router)
}

pub fn v1_api_mapping_files_register_with_permissions(app_state: &Arc<AppState>) -> Router<Arc<AppState>> {
    register_config_files_with_permissions(ConfigFileKind::Mapping, app_state)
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
