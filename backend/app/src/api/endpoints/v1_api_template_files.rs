use super::{
    v1_api_config_files::{
        file_for_path_in_message, read_sources_dto, register_config_files, register_config_files_with_permissions,
        validation_error, yaml_error_position, ConfigFileKind, ValidationError,
    },
    v1_api_mapping_files::{attribute_prepare_error, mapping_compile_file},
};
use crate::{
    api::model::AppState,
    model::{ApiProxyConfig, TargetUser},
};
use axum::Router;
use shared::{
    foundation::get_filter,
    model::{ApiProxyConfigDto, HdHomeRunDeviceOverview, MappingsDto, PatternTemplate, Prepare, TemplateDefinitionDto},
};
use std::{path::PathBuf, sync::Arc};
use tuliprox_core::model::CompiledMappings;

#[cfg(test)]
const MAX_TEMPLATE_FILE_TEXT_BYTES: usize = super::v1_api_config_files::MAX_CONFIG_FILE_TEXT_BYTES;

pub(crate) struct TemplateValidationInput {
    /// Name, path and text (with the changes applied) of every file.
    pub(crate) files: Vec<(String, PathBuf, String)>,
    pub(crate) replaced_names: Vec<String>,
    pub(crate) sources_path: String,
    pub(crate) mapping_path: String,
    pub(crate) api_proxy_path: String,
    pub(crate) stored_users: Vec<TargetUser>,
    pub(crate) hdhr: Option<HdHomeRunDeviceOverview>,
}

fn parse_template_files(
    input: &TemplateValidationInput,
) -> Result<Vec<(String, PathBuf, TemplateDefinitionDto)>, ValidationError> {
    let mut parsed = Vec::with_capacity(input.files.len());
    for (name, path, text) in &input.files {
        match tuliprox_core::utils::parse_templates_text(text, true) {
            Ok(dto) => parsed.push((name.clone(), path.clone(), dto)),
            Err(err) => {
                let (line, column) = yaml_error_position::<TemplateDefinitionDto>(text);
                // The parser quotes the text around an error. Only the edited text may come back.
                let message = if input.replaced_names.iter().any(|replaced| replaced == name) {
                    err.to_string()
                } else {
                    format!("Template file '{name}' can't be read, correct it first")
                };
                return Err(ValidationError { message, file: Some(name.clone()), line, column, in_script: false });
            }
        }
    }
    Ok(parsed)
}

struct DiskMappings {
    parsed: Vec<(String, PathBuf, MappingsDto)>,
    raw_texts: Vec<String>,
    inline_templates: Vec<PatternTemplate>,
}

/// Parses the mapping files on disk with their raw texts and inline templates.
fn parse_disk_mappings(mapping_path: &str) -> Result<DiskMappings, ValidationError> {
    let entries = tuliprox_core::utils::list_mapping_files(mapping_path)
        .map_err(|_| validation_error("The mapping file can't be read, correct it first".to_string(), None))?;
    let mut parsed = Vec::with_capacity(entries.len());
    let mut raw_texts = Vec::with_capacity(entries.len());
    let mut inline_templates: Vec<PatternTemplate> = Vec::new();
    for (name, path) in entries {
        let unreadable =
            || validation_error(format!("Mapping file '{name}' can't be read, correct it first"), Some(name.clone()));
        let text = std::fs::read_to_string(&path).map_err(|_| unreadable())?;
        let dto = tuliprox_core::utils::parse_mappings_text(&text, true).map_err(|_| unreadable())?;
        if let Some(templates) = &dto.mappings.templates {
            inline_templates.extend(templates.iter().cloned());
        }
        raw_texts.push(text);
        parsed.push((name, path, dto));
    }
    Ok(DiskMappings { parsed, raw_texts, inline_templates })
}

fn validate_mappings_with_templates(
    parsed: &[(String, PathBuf, MappingsDto)],
    raw_texts: &[String],
    prepared_templates: Option<&[PatternTemplate]>,
) -> Result<(), ValidationError> {
    let merge_input: Vec<(PathBuf, MappingsDto)> =
        parsed.iter().map(|(_, path, dto)| (path.clone(), dto.clone())).collect();
    let merged = tuliprox_core::utils::merge_mapping_definitions(merge_input).map_err(|err| {
        let message = err.to_string();
        let candidates: Vec<(String, PathBuf)> =
            parsed.iter().map(|(name, path, _)| (name.clone(), path.clone())).collect();
        let file = file_for_path_in_message(&message, &candidates);
        validation_error(message, file)
    })?;

    let mut prepared_merged = merged.clone();
    if let Err(err) = prepared_merged.mappings.prepare(prepared_templates) {
        let (file, line, column) = attribute_prepare_error(parsed, prepared_templates, raw_texts);
        return Err(ValidationError { message: err.to_string(), file, line, column, in_script: line.is_some() });
    }
    CompiledMappings::try_from(&prepared_merged).map_err(|err| {
        let message = err.to_string();
        let file = mapping_compile_file(&message, parsed);
        validation_error(message, file)
    })?;
    Ok(())
}

/// Validates the complete template set held in `input`, in memory, with the
/// preparation of the normal config load: YAML parse of every template
/// file, duplicate check and template preparation across the template
/// files and the inline templates of `source.yml` and the mapping files,
/// sources preparation, mapping merge, filter and mapper preparation and
/// compilation, and the user filters of `api-proxy.yml` and the user database.
pub(crate) fn validate_template_set(input: &TemplateValidationInput) -> Result<(), ValidationError> {
    let parsed_files = parse_template_files(input)?;
    let mut sources_dto = read_sources_dto(&input.sources_path)?;
    let sources_inline = sources_dto.as_ref().and_then(|dto| dto.templates.clone());
    let DiskMappings { parsed: parsed_mappings, raw_texts: raw_mapping_texts, inline_templates: mapping_inline } =
        parse_disk_mappings(&input.mapping_path)?;

    let mut groups: Vec<(String, Vec<PatternTemplate>)> =
        parsed_files.iter().map(|(_, path, dto)| (path.display().to_string(), dto.templates.clone())).collect();
    if let Some(templates) = sources_inline {
        groups.push(("source.yml inline templates".to_string(), templates));
    }
    if !mapping_inline.is_empty() {
        groups.push(("mapping.yml inline templates".to_string(), mapping_inline));
    }
    let bundle = crate::config_loader::build_prepared_template_bundle(&groups).map_err(|err| {
        let message = err.to_string();
        let candidates: Vec<(String, PathBuf)> =
            parsed_files.iter().map(|(name, path, _)| (name.clone(), path.clone())).collect();
        let file = file_for_path_in_message(&message, &candidates);
        validation_error(message, file)
    })?;
    let prepared_templates = bundle.prepared;

    if let Some(dto) = sources_dto.as_mut() {
        dto.prepare(true, input.hdhr.as_ref(), prepared_templates.as_deref())
            .map_err(|err| validation_error(format!("source.yml: {err}"), None))?;
    }

    validate_mappings_with_templates(&parsed_mappings, &raw_mapping_texts, prepared_templates.as_deref())?;

    let api_proxy = crate::config_loader::read_api_proxy_file_with_templates(
        &input.api_proxy_path,
        true,
        prepared_templates.as_deref(),
    )
    .map_err(|err| validation_error(err.to_string(), None))?;
    if let Some(api_proxy) = api_proxy {
        validate_stored_user_filters(&api_proxy, &input.stored_users, prepared_templates)?;
    }
    Ok(())
}

/// The filters of the accounts that take effect after the merge with the user database.
fn validate_stored_user_filters(
    api_proxy: &ApiProxyConfigDto,
    stored_users: &[TargetUser],
    templates: Option<Vec<PatternTemplate>>,
) -> Result<(), ValidationError> {
    if stored_users.is_empty() {
        return Ok(());
    }
    let templates: Option<Arc<[PatternTemplate]>> = templates.map(Arc::from);
    let file_users = ApiProxyConfig::from_dto_with_templates(api_proxy, templates.clone()).user;
    let merged = crate::config_loader::merged_user_candidate(&file_users, stored_users, api_proxy.use_user_db);
    for user in merged.iter().flat_map(|target| &target.credentials) {
        if let Some(filter) = &user.filter {
            get_filter(filter, templates.as_deref())
                .map_err(|err| validation_error(format!("Filter of user {}: {err}", user.username), None))?;
        }
    }
    Ok(())
}

pub fn v1_api_template_files_register(router: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    register_config_files(ConfigFileKind::Template, router)
}

pub fn v1_api_template_files_register_with_permissions(app_state: &Arc<AppState>) -> Router<Arc<AppState>> {
    register_config_files_with_permissions(ConfigFileKind::Template, app_state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{config_file::ConfigFile, model::AppState};
    use axum::{
        body::{to_bytes, Body},
        http::{Method, Request, StatusCode},
    };
    use shared::model::{ConfigFileCheckResultDto, ConfigFileDto, ConfigFileErrorDto, ConfigFileSavedDto};
    use std::{path::PathBuf, sync::Arc};
    use tower::ServiceExt;

    const EMPTY_SOURCES: &str = "inputs: []\nsources: []\n";
    const EMPTY_MAPPING: &str = "mappings:\n  mapping: []\n";

    const KEEP_GROUP: &str =
        "templates:\n  - name: KEEP\n    value: 'Sports'\n  - name: GROUP\n    value: '\"Sports\"'\n";

    const KEEP_ONLY: &str = "templates:\n  - name: KEEP\n    value: 'Sports'\n";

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

    /// Builds a state whose template configuration is a directory
    /// `templates.d` below the temp root, or the single file `template.yml`
    /// when `single_file` is set (the one entry of `files`).
    fn setup(
        files: &[(&str, &str)],
        sources: &str,
        mapping_text: &str,
        api_proxy: Option<&str>,
        single_file: bool,
    ) -> Setup {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        std::fs::write(root.join("source.yml"), sources).expect("write source.yml");
        std::fs::write(root.join("mapping.yml"), mapping_text).expect("write mapping.yml");
        if let Some(api_proxy) = api_proxy {
            std::fs::write(root.join("api-proxy.yml"), api_proxy).expect("write api-proxy.yml");
        }
        let template_path = if single_file {
            let path = root.join("template.yml");
            std::fs::write(&path, files[0].1).expect("write template file");
            path
        } else {
            let template_dir = root.join("templates.d");
            std::fs::create_dir_all(&template_dir).expect("create template dir");
            for (name, text) in files {
                let path = template_dir.join(name);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).expect("create template subdir");
                }
                std::fs::write(&path, text).expect("write template file");
            }
            template_dir
        };
        let mapping_path = root.join("mapping.yml");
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
        paths.api_proxy_file_path = root.join("api-proxy.yml").to_string_lossy().into_owned();
        app_state.app_config.paths.store(Arc::new(paths));
        let router = v1_api_template_files_register(Router::new()).with_state(Arc::clone(&app_state));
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
    async fn a_broken_user_database_does_not_block_templates_without_api_proxy_file() {
        // No api-proxy.yml: the stored users are never checked, so their broken
        // database must not block the template check.
        let setup1 = setup(&[("a.yml", KEEP_ONLY)], EMPTY_SOURCES, EMPTY_MAPPING, None, false);
        std::fs::create_dir(setup1.file("api_user.db")).expect("write broken user db marker");
        let (status, body) = call(
            setup1.router.clone(),
            Method::POST,
            "/config/template-files/check",
            Some(serde_json::json!({ "name": "a.yml", "text": KEEP_ONLY, "hash": hash_of_text(KEEP_ONLY) })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");

        // With an api-proxy.yml the stored users are checked, so the broken
        // database blocks the check again.
        let setup2 = setup(&[("a.yml", KEEP_ONLY)], EMPTY_SOURCES, EMPTY_MAPPING, Some("user: []\n"), false);
        std::fs::create_dir(setup2.file("api_user.db")).expect("write broken user db marker");
        let (status, body) = call(
            setup2.router.clone(),
            Method::POST,
            "/config/template-files/check",
            Some(serde_json::json!({ "name": "a.yml", "text": KEEP_ONLY, "hash": hash_of_text(KEEP_ONLY) })),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "body: {body}");
    }

    #[tokio::test]
    async fn get_lists_directory_in_merge_order_with_names_text_and_hash() {
        let beta = "templates:\n  - name: BETA\n    value: 'Beta'\n";
        let setup = setup(&[("b.yml", beta), ("a.yml", KEEP_GROUP)], EMPTY_SOURCES, EMPTY_MAPPING, None, false);

        let (status, body) = call(setup.router.clone(), Method::GET, "/config/template-files", None).await;

        assert_eq!(status, StatusCode::OK);
        let files: Vec<ConfigFileDto> = serde_json::from_str(&body).expect("list body");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].name, "a.yml");
        assert_eq!(files[0].text, KEEP_GROUP);
        assert_eq!(files[0].hash, hash_of_text(KEEP_GROUP));
        assert_eq!(files[0].names, vec!["KEEP".to_string(), "GROUP".to_string()]);
        assert_eq!(files[1].name, "b.yml");
        assert_eq!(files[1].names, vec!["BETA".to_string()]);
    }

    #[tokio::test]
    async fn get_missing_template_file_lists_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        std::fs::write(root.join("source.yml"), EMPTY_SOURCES).expect("write source.yml");
        std::fs::write(root.join("mapping.yml"), EMPTY_MAPPING).expect("write mapping.yml");
        let config = crate::model::Config {
            storage_dir: root.join("storage").to_string_lossy().into_owned(),
            backup_dir: Some(root.join("backup").to_string_lossy().into_owned()),
            template_path: Some(root.join("template.yml").to_string_lossy().into_owned()),
            mapping_path: Some(root.join("mapping.yml").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let app_state = crate::api::model::create_test_app_state(config);
        let mut paths = (**app_state.app_config.paths.load()).clone();
        paths.config_path = root.to_string_lossy().into_owned();
        paths.sources_file_path = root.join("source.yml").to_string_lossy().into_owned();
        paths.mapping_file_path = Some(root.join("mapping.yml").to_string_lossy().into_owned());
        paths.template_file_path = Some(root.join("template.yml").to_string_lossy().into_owned());
        paths.api_proxy_file_path = root.join("api-proxy.yml").to_string_lossy().into_owned();
        app_state.app_config.paths.store(Arc::new(paths));
        let router = v1_api_template_files_register(Router::new()).with_state(app_state);

        let (status, body) = call(router, Method::GET, "/config/template-files", None).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "[]");
    }

    #[tokio::test]
    async fn single_file_configuration_lists_and_saves() {
        let setup = setup(&[("template.yml", KEEP_GROUP)], EMPTY_SOURCES, EMPTY_MAPPING, None, true);

        let (status, body) = call(setup.router.clone(), Method::GET, "/config/template-files", None).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let files: Vec<ConfigFileDto> = serde_json::from_str(&body).expect("list body");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "template.yml");
        assert_eq!(files[0].names, vec!["KEEP".to_string(), "GROUP".to_string()]);

        let updated = KEEP_GROUP.replace("'Sports'\n  - name: GROUP", "'News'\n  - name: GROUP");
        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/template-files/template.yml",
            Some(save_body(&updated, &hash_of_text(KEEP_GROUP))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(setup.read("template.yml"), updated.as_bytes());
    }

    #[tokio::test]
    async fn put_saves_byte_for_byte_and_keeps_comments() {
        let setup = setup(&[("a.yml", KEEP_GROUP)], EMPTY_SOURCES, EMPTY_MAPPING, None, false);
        let updated = format!("# keep this comment\n{}", KEEP_GROUP.replace("value: 'Sports'", "value: 'News'"));

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/template-files/a.yml",
            Some(save_body(&updated, &hash_of_text(KEEP_GROUP))),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "body: {body}");
        let saved: ConfigFileSavedDto = serde_json::from_str(&body).expect("saved body");
        assert_eq!(saved.name, "a.yml");
        assert_eq!(saved.hash, hash_of_text(&updated));
        assert_eq!(setup.read("templates.d/a.yml"), updated.as_bytes());
        let backups: Vec<_> = std::fs::read_dir(setup.file("backup")).expect("backup dir").collect();
        assert_eq!(backups.len(), 1, "the replaced file must be backed up");
    }

    #[tokio::test]
    async fn put_with_stale_hash_conflicts_and_leaves_file_unchanged() {
        let setup = setup(&[("a.yml", KEEP_GROUP)], EMPTY_SOURCES, EMPTY_MAPPING, None, false);
        let updated = KEEP_GROUP.replace("value: 'Sports'", "value: 'News'");

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/template-files/a.yml",
            Some(save_body(&updated, &hash_of_text("something else"))),
        )
        .await;

        assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
        let error: ConfigFileErrorDto = serde_json::from_str(&body).expect("error body");
        assert_eq!(error.file.as_deref(), Some("a.yml"));
        assert_eq!(error.hash.as_deref(), Some(hash_of_text(KEEP_GROUP).as_str()));
        assert_eq!(setup.read("templates.d/a.yml"), KEEP_GROUP.as_bytes());
    }

    #[tokio::test]
    async fn put_invalid_yaml_is_refused_with_file_line_and_column_and_leaves_file_unchanged() {
        let setup = setup(&[("a.yml", KEEP_GROUP)], EMPTY_SOURCES, EMPTY_MAPPING, None, false);
        let invalid = "templates:\n  - name: KEEP\n    value: [broken\n";

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/template-files/a.yml",
            Some(save_body(invalid, &hash_of_text(KEEP_GROUP))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        let error: ConfigFileErrorDto = serde_json::from_str(&body).expect("error body");
        assert_eq!(error.file.as_deref(), Some("a.yml"));
        assert_eq!(error.line, Some(3));
        assert_eq!(error.column, Some(12));
        assert!(!error.in_script, "the position is in the file");
        assert_eq!(setup.read("templates.d/a.yml"), KEEP_GROUP.as_bytes());
    }

    #[tokio::test]
    async fn put_duplicate_template_name_across_files_is_refused() {
        let duplicate = "templates:\n  - name: KEEP\n    value: 'Other'\n";
        let setup = setup(&[("a.yml", KEEP_GROUP), ("b.yml", duplicate)], EMPTY_SOURCES, EMPTY_MAPPING, None, false);

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/template-files/b.yml",
            Some(save_body(duplicate, &hash_of_text(duplicate))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        let error: ConfigFileErrorDto = serde_json::from_str(&body).expect("error body");
        assert!(error.error.contains("KEEP"), "error must name the duplicate: {}", error.error);
        assert_eq!(setup.read("templates.d/a.yml"), KEEP_GROUP.as_bytes());
        assert_eq!(setup.read("templates.d/b.yml"), duplicate.as_bytes());
    }

    const SOURCES_USING_KEEP: &str = "inputs:\n  - name: demo\n    type: m3u\n    url: http://provider.example/test.m3u\nsources:\n  - inputs: [demo]\n    targets:\n      - name: Main\n        filter: 'Group ~ \"!KEEP!\"'\n        output:\n          - type: m3u\n";

    #[tokio::test]
    async fn put_removing_a_template_used_by_a_target_filter_is_refused() {
        let setup = setup(&[("a.yml", KEEP_GROUP)], SOURCES_USING_KEEP, EMPTY_MAPPING, None, false);
        let without_keep = "templates:\n  - name: GROUP\n    value: '\"Sports\"'\n";

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/template-files/a.yml",
            Some(save_body(without_keep, &hash_of_text(KEEP_GROUP))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        let error: ConfigFileErrorDto = serde_json::from_str(&body).expect("error body");
        assert!(error.error.contains("!KEEP!"), "error must name the placeholder: {}", error.error);
        assert!(error.error.contains("source.yml"), "error must name the place: {}", error.error);
        assert_eq!(setup.read("templates.d/a.yml"), KEEP_GROUP.as_bytes());
    }

    const MAPPING_USING_GROUP: &str = "mappings:\n  mapping:\n    - id: sports\n      mapper:\n        - filter: 'Name ~ \".*\"'\n          script: |\n            @Group = !GROUP!\n";

    #[tokio::test]
    async fn put_removing_a_template_used_by_a_mapping_is_refused() {
        let setup = setup(&[("a.yml", KEEP_GROUP)], EMPTY_SOURCES, MAPPING_USING_GROUP, None, false);

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/template-files/a.yml",
            Some(save_body(KEEP_ONLY, &hash_of_text(KEEP_GROUP))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        let error: ConfigFileErrorDto = serde_json::from_str(&body).expect("error body");
        assert_eq!(error.file.as_deref(), Some("mapping.yml"), "body: {body}");
        assert_eq!(setup.read("templates.d/a.yml"), KEEP_GROUP.as_bytes());
    }

    const API_PROXY_USING_KEEP: &str = "server:\n  - name: default\n    protocol: http\n    host: 127.0.0.1\n    port: \"8901\"\n    timezone: Europe/Paris\n    message: Welcome\nuser:\n  - target: Main\n    credentials:\n      - username: alice\n        password: secretpw\n        server: default\n        filter: 'Group ~ \"!KEEP!\"'\n";

    #[tokio::test]
    async fn put_removing_a_template_used_by_a_user_filter_is_refused() {
        let setup = setup(&[("a.yml", KEEP_GROUP)], EMPTY_SOURCES, EMPTY_MAPPING, Some(API_PROXY_USING_KEEP), false);
        let without_keep = "templates:\n  - name: GROUP\n    value: '\"Sports\"'\n";

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/template-files/a.yml",
            Some(save_body(without_keep, &hash_of_text(KEEP_GROUP))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        let error: ConfigFileErrorDto = serde_json::from_str(&body).expect("error body");
        assert!(error.error.contains("alice"), "error must name the user: {}", error.error);
        assert!(error.error.contains("!KEEP!"), "error must name the placeholder: {}", error.error);
        assert_eq!(setup.read("templates.d/a.yml"), KEEP_GROUP.as_bytes());
    }

    #[tokio::test]
    async fn check_validates_without_writing() {
        let setup = setup(&[("a.yml", KEEP_GROUP)], EMPTY_SOURCES, EMPTY_MAPPING, None, false);
        let invalid = "templates:\n  - name: KEEP\n    value: [broken\n";

        let (status, body) = call(
            setup.router.clone(),
            Method::POST,
            "/config/template-files/check",
            Some(serde_json::json!({ "name": "a.yml", "text": invalid })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert_eq!(setup.read("templates.d/a.yml"), KEEP_GROUP.as_bytes());

        let updated = KEEP_GROUP.replace("value: 'Sports'", "value: 'News'");
        let (status, body) = call(
            setup.router.clone(),
            Method::POST,
            "/config/template-files/check",
            Some(serde_json::json!({ "name": "a.yml", "text": updated, "hash": hash_of_text(KEEP_GROUP) })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let result: ConfigFileCheckResultDto = serde_json::from_str(&body).expect("check body");
        assert!(result.valid);
        assert_eq!(setup.read("templates.d/a.yml"), KEEP_GROUP.as_bytes(), "check must not write");
    }

    #[tokio::test]
    async fn path_tricks_and_unknown_names_are_refused() {
        let setup = setup(&[("a.yml", KEEP_GROUP)], EMPTY_SOURCES, EMPTY_MAPPING, None, false);
        for (name, expected) in [
            ("../source.yml", StatusCode::BAD_REQUEST),
            ("/abs.yml", StatusCode::BAD_REQUEST),
            ("a\\b.yml", StatusCode::BAD_REQUEST),
            ("missing.yml", StatusCode::NOT_FOUND),
        ] {
            let (status, body) = call(
                setup.router.clone(),
                Method::POST,
                "/config/template-files/check",
                Some(serde_json::json!({ "name": name, "text": KEEP_GROUP })),
            )
            .await;
            assert_eq!(status, expected, "name {name}: body: {body}");
        }
        assert_eq!(setup.read("source.yml"), EMPTY_SOURCES.as_bytes());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_leaving_the_directory_is_refused() {
        let setup = setup(&[("a.yml", KEEP_GROUP)], EMPTY_SOURCES, EMPTY_MAPPING, None, false);
        let outside = setup.root().join("outside.yml");
        std::fs::write(&outside, KEEP_GROUP).expect("write outside file");
        std::os::unix::fs::symlink(&outside, setup.file("templates.d/evil.yml")).expect("create symlink");

        let (status, body) = call(setup.router.clone(), Method::GET, "/config/template-files", None).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let files: Vec<ConfigFileDto> = serde_json::from_str(&body).expect("list body");
        assert_eq!(files.iter().map(|file| file.name.as_str()).collect::<Vec<_>>(), vec!["a.yml"]);

        let (status, body) = call(
            setup.router.clone(),
            Method::POST,
            "/config/template-files/check",
            Some(serde_json::json!({ "name": "evil.yml", "text": KEEP_GROUP })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/template-files/evil.yml",
            Some(save_body(KEEP_GROUP, &hash_of_text(KEEP_GROUP))),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert_eq!(std::fs::read(&outside).expect("read outside"), KEEP_GROUP.as_bytes());
    }

    #[tokio::test]
    async fn a_template_used_by_a_stored_user_can_not_be_removed() {
        let api_proxy = API_PROXY_USING_KEEP
            .replace("        filter: 'Group ~ \"!KEEP!\"'\n", "")
            .replace("user:\n", "use_user_db: true\nuser:\n");
        let setup = setup(&[("a.yml", KEEP_GROUP)], EMPTY_SOURCES, EMPTY_MAPPING, Some(&api_proxy), false);
        let mut carol = crate::model::ProxyUserCredentials::default();
        carol.username = "carol".to_string();
        carol.password = "pw".to_string();
        carol.filter = Some("Group ~ \"!KEEP!\"".to_string());
        let stored = TargetUser { target: "Main".to_string(), credentials: vec![Arc::new(carol)] };
        crate::repository::store_api_user(&setup.app_state.app_config, &[stored]).await.expect("store user");
        let check = |text: &str| {
            call(
                setup.router.clone(),
                Method::POST,
                "/config/template-files/check",
                Some(serde_json::json!({ "name": "a.yml", "text": text })),
            )
        };

        let (status, body) = check("templates:\n  - name: GROUP\n    value: '\"Sports\"'\n").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        let error: ConfigFileErrorDto = serde_json::from_str(&body).expect("error body");
        assert!(error.error.contains("carol"), "error must name the user: {}", error.error);

        let (status, body) = check(&KEEP_GROUP.replace("value: 'Sports'", "value: 'News'")).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
    }

    #[tokio::test]
    async fn an_error_of_the_api_proxy_file_does_not_show_a_resolved_token() {
        std::env::set_var("TULIPROX_TF_SECRET_C", "shared-user-token");
        let user = |name: &str| {
            format!("      - username: {name}\n        password: pw\n        token: '${{env:TULIPROX_TF_SECRET_C}}'\n        server: default\n")
        };
        let head = API_PROXY_USING_KEEP.split("      - username").next().expect("server part");
        let api_proxy = format!("{head}{}{}", user("alice"), user("bob"));
        let setup = setup(&[("a.yml", KEEP_GROUP)], EMPTY_SOURCES, EMPTY_MAPPING, Some(&api_proxy), false);
        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/template-files/a.yml",
            Some(save_body(KEEP_ONLY, &hash_of_text(KEEP_GROUP))),
        )
        .await;
        std::env::remove_var("TULIPROX_TF_SECRET_C");
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert!(body.contains("Non unique user token"), "body: {body}");
        assert!(!body.contains("shared-user-token"), "secret leaked in body: {body}");
    }

    #[tokio::test]
    async fn env_references_are_never_resolved_in_answers_or_on_disk() {
        std::env::set_var("TULIPROX_TF_SECRET_A", "topsecret-value-a");
        let with_env = KEEP_GROUP.replace("value: 'Sports'", "value: '${env:TULIPROX_TF_SECRET_A}'");
        let setup = setup(&[("a.yml", &with_env)], EMPTY_SOURCES, EMPTY_MAPPING, None, false);

        let (status, body) = call(setup.router.clone(), Method::GET, "/config/template-files", None).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert!(body.contains("${env:TULIPROX_TF_SECRET_A}"), "body: {body}");
        assert!(!body.contains("topsecret-value-a"), "secret leaked in body: {body}");

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/template-files/a.yml",
            Some(save_body(&with_env, &hash_of_text(&with_env))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert!(!body.contains("topsecret-value-a"), "secret leaked in body: {body}");
        assert_eq!(setup.read("templates.d/a.yml"), with_env.as_bytes());
        std::env::remove_var("TULIPROX_TF_SECRET_A");
    }

    #[tokio::test]
    async fn env_values_never_reach_error_answers() {
        std::env::set_var("TULIPROX_TF_SECRET_B", "broken: [secretvalue");
        let with_env = "templates:\n  - name: KEEP\n    value: ${env:TULIPROX_TF_SECRET_B}\n";
        let setup = setup(&[("a.yml", KEEP_GROUP)], EMPTY_SOURCES, EMPTY_MAPPING, None, false);

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/template-files/a.yml",
            Some(save_body(with_env, &hash_of_text(KEEP_GROUP))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert!(!body.contains("secretvalue"), "secret leaked in body: {body}");
        assert!(!body.contains("broken: [secretvalue"), "secret leaked in body: {body}");
        assert_eq!(setup.read("templates.d/a.yml"), KEEP_GROUP.as_bytes());
        std::env::remove_var("TULIPROX_TF_SECRET_B");
    }

    #[tokio::test]
    async fn the_list_never_resolves_an_env_reference_in_a_template_name() {
        std::env::set_var("TULIPROX_TF_LISTED_NAME", "resolved-name");
        let text = KEEP_GROUP.replace("name: KEEP", "name: \"${env:TULIPROX_TF_LISTED_NAME}\"");
        let setup = setup(&[("a.yml", &text)], EMPTY_SOURCES, EMPTY_MAPPING, None, false);

        let (status, body) = call(setup.router.clone(), Method::GET, "/config/template-files", None).await;

        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("resolved-name"), "body: {body}");
        let files: Vec<ConfigFileDto> = serde_json::from_str(&body).expect("list body");
        assert_eq!(files[0].names[0], "${env:TULIPROX_TF_LISTED_NAME}");
        std::env::remove_var("TULIPROX_TF_LISTED_NAME");
    }

    #[tokio::test]
    async fn put_changing_a_template_updates_the_target_filters_that_use_it() {
        let setup = setup(&[("a.yml", KEEP_ONLY)], SOURCES_USING_KEEP, EMPTY_MAPPING, None, false);
        ConfigFile::load_sources(&setup.app_state).await.expect("load sources");
        let filter = || {
            let sources = setup.app_state.app_config.sources.load();
            format!("{:?}", sources.sources[0].targets[0].filter)
        };
        assert!(filter().contains("Sports"), "{}", filter());

        let updated = KEEP_ONLY.replace("value: 'Sports'", "value: 'News'");
        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/template-files/a.yml",
            Some(save_body(&updated, &hash_of_text(KEEP_ONLY))),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert!(filter().contains("News") && !filter().contains("Sports"), "{}", filter());
    }

    #[tokio::test]
    async fn a_broken_template_file_can_be_repaired() {
        let broken = "templates:\n  - name: KEEP\n    value: [broken\n";
        let setup = setup(&[("a.yml", broken)], EMPTY_SOURCES, EMPTY_MAPPING, None, false);

        let (status, body) = call(setup.router.clone(), Method::GET, "/config/template-files", None).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let files: Vec<ConfigFileDto> = serde_json::from_str(&body).expect("list body");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].text, broken);
        assert_eq!(files[0].hash, hash_of_text(broken));
        assert_eq!(files[0].names, Vec::<String>::new());

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/template-files/a.yml",
            Some(save_body(KEEP_GROUP, &hash_of_text(broken))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(setup.read("templates.d/a.yml"), KEEP_GROUP.as_bytes());

        let (status, body) = call(setup.router.clone(), Method::GET, "/config/template-files", None).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let files: Vec<ConfigFileDto> = serde_json::from_str(&body).expect("list body");
        assert_eq!(files[0].names, vec!["KEEP".to_string(), "GROUP".to_string()]);
    }

    #[tokio::test]
    async fn two_concurrent_saves_exactly_one_wins() {
        let setup = setup(&[("a.yml", KEEP_ONLY)], EMPTY_SOURCES, EMPTY_MAPPING, None, false);
        let first_text = KEEP_ONLY.replace("value: 'Sports'", "value: 'News'");
        let second_text = KEEP_ONLY.replace("value: 'Sports'", "value: 'Docs'");
        let hash = hash_of_text(KEEP_ONLY);

        let router_one = setup.router.clone();
        let router_two = setup.router.clone();
        let first = first_text.clone();
        let second = second_text.clone();
        let hash_one = hash.clone();
        let handle_one = tokio::spawn(async move {
            call(router_one, Method::PUT, "/config/template-files/a.yml", Some(save_body(&first, &hash_one))).await.0
        });
        let handle_two = tokio::spawn(async move {
            call(router_two, Method::PUT, "/config/template-files/a.yml", Some(save_body(&second, &hash))).await.0
        });
        let mut statuses =
            vec![handle_one.await.expect("first save task"), handle_two.await.expect("second save task")];
        statuses.sort_by_key(StatusCode::as_u16);

        assert_eq!(statuses, vec![StatusCode::OK, StatusCode::CONFLICT]);
        let on_disk = setup.read("templates.d/a.yml");
        assert!(
            on_disk == first_text.as_bytes() || on_disk == second_text.as_bytes(),
            "the winner's text must be on disk"
        );
    }

    #[tokio::test]
    async fn put_oversized_text_is_refused() {
        let setup = setup(&[("a.yml", KEEP_GROUP)], EMPTY_SOURCES, EMPTY_MAPPING, None, false);
        let oversized = "x".repeat(MAX_TEMPLATE_FILE_TEXT_BYTES + 1);

        let (status, body) = call(
            setup.router.clone(),
            Method::PUT,
            "/config/template-files/a.yml",
            Some(save_body(&oversized, &hash_of_text(KEEP_GROUP))),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert!(body.contains("too large"), "unexpected body: {body}");
        assert_eq!(setup.read("templates.d/a.yml"), KEEP_GROUP.as_bytes());
    }

    async fn call_changes(setup: &Setup, body: serde_json::Value) -> (StatusCode, String) {
        call(setup.router.clone(), Method::POST, "/config/template-files/changes", Some(body)).await
    }

    #[tokio::test]
    async fn changes_create_rename_delete_and_move_template_between_files() {
        let extra = "templates:\n  - name: EXTRA\n    value: 'Extra'\n";
        let setup = setup(&[("a.yml", KEEP_GROUP), ("b.yml", extra)], SOURCES_USING_KEEP, EMPTY_MAPPING, None, false);
        let group_only = "templates:\n  - name: GROUP\n    value: '\"Sports\"'\n";
        let moved_keep = "templates:\n  - name: KEEP\n    value: 'Moved'\n";
        let mut events = setup.app_state.event_manager.get_event_channel();

        let (status, body) = call_changes(
            &setup,
            serde_json::json!({
                "changes": [
                    { "op": "save", "name": "a.yml", "text": group_only, "hash": hash_of_text(KEEP_GROUP) },
                    { "op": "create", "name": "01_keep.yml", "text": moved_keep },
                    { "op": "rename", "name": "b.yml", "to": "02_extra.yml", "hash": hash_of_text(extra) }
                ]
            }),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "body: {body}");
        let files: Vec<ConfigFileDto> = serde_json::from_str(&body).expect("list body");
        assert_eq!(
            files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            vec!["01_keep.yml", "02_extra.yml", "a.yml"]
        );
        assert_eq!(files[0].names, vec!["KEEP".to_string()]);
        assert_eq!(setup.read("templates.d/01_keep.yml"), moved_keep.as_bytes());
        assert_eq!(setup.read("templates.d/02_extra.yml"), extra.as_bytes());
        assert_eq!(setup.read("templates.d/a.yml"), group_only.as_bytes());
        assert!(
            setup
                .app_state
                .app_config
                .file_locks
                .is_internal_write_revision(&setup.file("templates.d/01_keep.yml"))
                .await
        );
        assert!(
            setup
                .app_state
                .app_config
                .file_locks
                .is_internal_write_revision(&setup.file("templates.d/02_extra.yml"))
                .await
        );
        assert!(
            setup.app_state.app_config.file_locks.is_internal_write_revision(&setup.file("templates.d/a.yml")).await
        );

        let mut received = Vec::new();
        while let Ok(event) = events.try_recv() {
            if matches!(event, crate::api::model::EventMessage::ConfigChange(_)) {
                received.push(event);
            }
        }
        assert_eq!(received.len(), 1, "expected 1 config change event, got {received:?}");
        assert!(matches!(
            received[0],
            crate::api::model::EventMessage::ConfigChange(shared::model::ConfigType::Template)
        ));
    }

    #[tokio::test]
    async fn changes_deleting_a_used_template_is_refused() {
        let extra = "templates:\n  - name: EXTRA\n    value: 'Extra'\n";
        let setup = setup(&[("a.yml", KEEP_GROUP), ("b.yml", extra)], SOURCES_USING_KEEP, EMPTY_MAPPING, None, false);

        let (status, body) = call_changes(
            &setup,
            serde_json::json!({
                "changes": [{ "op": "delete", "name": "a.yml", "hash": hash_of_text(KEEP_GROUP) }]
            }),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert!(body.contains("!KEEP!"), "body: {body}");
        assert!(setup.file("templates.d/a.yml").exists());
    }

    #[tokio::test]
    async fn changes_dry_run_and_single_file_and_rollback_work_for_templates() {
        use tuliprox_core::model::NamedProxyConfig;
        let extra = "templates:\n  - name: EXTRA\n    value: 'Extra'\n";
        let setup_dir = setup(&[("a.yml", KEEP_GROUP), ("b.yml", extra)], EMPTY_SOURCES, EMPTY_MAPPING, None, false);

        let (status, body) = call_changes(
            &setup_dir,
            serde_json::json!({
                "changes": [{ "op": "delete", "name": "b.yml", "hash": hash_of_text(extra) }],
                "dry_run": true
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let files: Vec<ConfigFileDto> = serde_json::from_str(&body).expect("list body");
        assert_eq!(files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), vec!["a.yml"]);
        assert!(setup_dir.file("templates.d/b.yml").exists(), "dry run must not delete");

        let setup_single = setup(&[("template.yml", KEEP_GROUP)], EMPTY_SOURCES, EMPTY_MAPPING, None, true);
        let (status, body) = call_changes(
            &setup_single,
            serde_json::json!({ "changes": [{ "op": "delete", "name": "template.yml", "hash": hash_of_text(KEEP_GROUP) }] }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body: {body}");
        assert!(body.contains("directory"), "body: {body}");

        let dup = || NamedProxyConfig {
            name: "dup".into(),
            direct: true,
            proxy: None,
            providers: Vec::new(),
            inputs: Vec::new(),
            aliases: Vec::new(),
        };
        let mut config = (*setup_dir.app_state.app_config.config.load_full()).clone();
        config.proxies = vec![dup(), dup()];
        setup_dir.app_state.app_config.config.store(Arc::new(config));
        let (status, body) = call_changes(
            &setup_dir,
            serde_json::json!({
                "changes": [
                    { "op": "create", "name": "c.yml", "text": "templates:\n  - name: NEW_T\n    value: 'x'\n" },
                    { "op": "delete", "name": "b.yml", "hash": hash_of_text(extra) }
                ]
            }),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "body: {body}");
        assert!(!setup_dir.file("templates.d/c.yml").exists());
        assert_eq!(setup_dir.read("templates.d/b.yml"), extra.as_bytes());
    }
}
