//! Round-trip checks for saved configs that hold `${env:VAR}` references.
//! The completeness checks run the handler way as far as this crate
//! reaches: read with written sections and resolved, JSON, back to the
//! DTO, then the real save on a real file. The HTTP handler steps of the
//! app crate (mask restore and plugin list restore) stay out.

use serde_json::Value;
use shared::model::{ApiProxyConfigDto, ConfigDto, PlansConfigDto, SourcesConfigDto};

#[derive(Clone, Debug, PartialEq)]
enum Seg {
    Key(String),
    Idx(usize),
}

fn template(path: &[Seg]) -> String {
    path.iter()
        .map(|seg| match seg {
            Seg::Key(key) => key.clone(),
            Seg::Idx(_) => "*".to_string(),
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn leaf_paths(value: &Value) -> Vec<Vec<Seg>> {
    fn walk(value: &Value, path: &mut Vec<Seg>, out: &mut Vec<Vec<Seg>>) {
        match value {
            Value::Object(fields) => {
                for (key, field) in fields {
                    path.push(Seg::Key(key.clone()));
                    walk(field, path, out);
                    path.pop();
                }
            }
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    path.push(Seg::Idx(index));
                    walk(item, path, out);
                    path.pop();
                }
                if items.is_empty() {
                    out.push(path.clone());
                }
            }
            _ => out.push(path.clone()),
        }
    }
    let mut out = Vec::new();
    walk(value, &mut Vec::new(), &mut out);
    out
}

fn leaf_templates(value: &Value) -> Vec<String> { leaf_paths(value).iter().map(|path| template(path)).collect() }

fn get_path<'a>(value: &'a Value, path: &[Seg]) -> Option<&'a Value> {
    let mut current = value;
    for seg in path {
        current = match seg {
            Seg::Key(key) => current.get(key.as_str())?,
            Seg::Idx(index) => current.get(*index)?,
        };
    }
    Some(current)
}

fn set_path(value: &mut Value, path: &[Seg], leaf: Value) -> bool {
    let Some((last, parents)) = path.split_last() else { return false };
    let mut current = value;
    for seg in parents {
        current = match seg {
            Seg::Key(key) => match current.get_mut(key.as_str()) {
                Some(next) => next,
                None => return false,
            },
            Seg::Idx(index) => match current.get_mut(*index) {
                Some(next) => next,
                None => return false,
            },
        };
    }
    match last {
        Seg::Key(key) => match current.as_object_mut() {
            Some(fields) => {
                fields.insert(key.clone(), leaf);
                true
            }
            None => false,
        },
        Seg::Idx(index) => match current.as_array_mut() {
            Some(items) if *index < items.len() => {
                items[*index] = leaf;
                true
            }
            _ => false,
        },
    }
}

fn leaf_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

struct RefCase {
    path: Vec<Seg>,
    env_name: String,
}

/// Replaces every non-null leaf of `dto_json` by its own reference and
/// sets the variable to the leaf text. Empty lists and maps and null
/// leaves hold no reference and stay out.
fn all_refs(dto_json: &Value, prefix: &str) -> (Value, Vec<RefCase>) {
    let mut raw = dto_json.clone();
    let mut cases = Vec::new();
    for (index, path) in leaf_paths(dto_json).iter().enumerate() {
        let Some(old) = get_path(dto_json, path).cloned() else { continue };
        if old.is_null() || (old.is_array() && old.as_array().is_some_and(Vec::is_empty)) {
            continue;
        }
        if old.is_object() && old.as_object().is_some_and(serde_json::Map::is_empty) {
            continue;
        }
        let env_name = format!("{prefix}_{index}");
        std::env::set_var(&env_name, leaf_text(&old));
        assert!(set_path(&mut raw, path, Value::String(format!("${{env:{env_name}}}"))), "set {path:?}");
        cases.push(RefCase { path: path.clone(), env_name });
    }
    (raw, cases)
}

fn clear_cases(cases: &[RefCase]) {
    for case in cases {
        std::env::remove_var(&case.env_name);
    }
}

/// The YAML text of `raw` with its references marked the way the file
/// reader marks them on a read.
fn marked_yaml(raw: &Value, resolved: &Value) -> String {
    let mut raw = raw.clone();
    super::mark_env_scalars(&mut raw, resolved, "");
    assert!(!super::has_unmarkable_env_scalar(&raw), "a reference fits no YAML form");
    let mut scalars = Vec::new();
    super::take_env_scalars(&mut raw, &mut scalars);
    let text = crate::config_to_yaml(&raw).expect("yaml of refs");
    super::replace_env_scalars(&text, &scalars)
}

fn expected_tree(dto_json: &Value) -> Value {
    let text = crate::config_to_yaml(dto_json).expect("yaml of dto");
    shared::utils::yaml_from_reader(text.as_bytes()).expect("parse dto yaml")
}

fn check_written(written: &Value, cases: &[RefCase]) -> Vec<String> {
    let mut failures = Vec::new();
    for case in cases {
        match get_path(written, &case.path) {
            Some(Value::String(text)) if text.contains(&format!("${{env:{}}}", case.env_name)) => {}
            other => failures.push(format!("{}: holds {other:?}", template(&case.path))),
        }
    }
    failures
}

/// The leaves under `prefix` of the answer must still be references,
/// never the resolved text.
fn check_no_resolved(answer: &Value, prefix: &str, failures: &mut Vec<String>) {
    for path in leaf_paths(answer) {
        let stem = template(&path);
        if stem != prefix && !stem.starts_with(&format!("{prefix}.")) {
            continue;
        }
        match get_path(answer, &path) {
            Some(Value::String(text)) if text.contains("${env:") => {}
            other => failures.push(format!("{stem}: answer holds {other:?}")),
        }
    }
}

fn require_templates(dto_json: &Value, required: &[&str]) {
    let templates = leaf_templates(dto_json);
    let missing: Vec<&&str> = required
        .iter()
        .filter(|want| !templates.iter().any(|have| have == **want || have.starts_with(&format!("{want}."))))
        .collect();
    assert!(missing.is_empty(), "fixture misses blocks: {missing:?}");
}

async fn write_file(dir: &tempfile::TempDir, name: &str, text: &str) -> std::path::PathBuf {
    let file = dir.path().join(name);
    tokio::fs::write(&file, text).await.expect("write fixture file");
    file
}

#[tokio::test]
async fn config_fixture_leaves_survive_the_handler_way() {
    let dto: ConfigDto =
        shared::utils::yaml_from_reader(include_str!("testdata/complete_config.yml").as_bytes()).expect("fixture");
    let dto_json = serde_json::to_value(&dto).expect("fixture json");
    require_templates(
        &dto_json,
        &[
            "plugins.plugins.*.settings",
            "plugins.repositories.*.url",
            "subsonic.scrobbling.lastfm.api_key",
            "web_player.max_streams",
            "proxy.url",
            "proxies.*.url",
            "hdhomerun.devices.*.name",
            "ipcheck.url",
            "failover_groups.mode",
            "mcp.enabled",
            "jobs.playlist_update.queue_size",
            "metadata_update.tmdb.api_key",
            "reverse_proxy.trusted_proxies.*",
        ],
    );
    let (raw, cases) = all_refs(&dto_json, "COMPLETE_CONFIG");
    let dir = tempfile::tempdir().expect("temp dir");
    let file = write_file(&dir, "config.yml", &marked_yaml(&raw, &expected_tree(&dto_json))).await;
    let file_text = file.to_str().expect("utf-8");
    let written = crate::read_config_file_with_written_sections(file_text).expect("written read");
    let resolved = crate::read_config_file(file_text, true, false).expect("resolved read");
    let answer = serde_json::to_value(&written).expect("answer json");
    let mut failures = Vec::new();
    check_no_resolved(&answer, "plugins.plugins.*.settings", &mut failures);
    check_no_resolved(&answer, "plugins.repositories.*.url", &mut failures);
    let wanted: ConfigDto = serde_json::from_value(answer).expect("answer back to dto");
    crate::save_main_config(file_text, &dir.path().join("backup").to_string_lossy(), &wanted).await.expect("save");
    let text = tokio::fs::read_to_string(&file).await.expect("saved file");
    let saved: Value = shared::utils::yaml_from_reader(text.as_bytes()).expect("parse saved");
    failures.extend(check_written(&saved, &cases));
    let reread = crate::read_config_file(file_text, true, false).expect("reread");
    if serde_json::to_value(&reread).expect("reread json") != serde_json::to_value(&resolved).expect("resolved json") {
        failures.push("resolved reread differs".to_string());
    }
    clear_cases(&cases);
    assert!(failures.is_empty(), "config completeness failures:\n{}", failures.join("\n"));
}

#[tokio::test]
async fn sources_fixture_leaves_survive_the_handler_way() {
    let dto: SourcesConfigDto =
        shared::utils::yaml_from_reader(include_str!("testdata/complete_source.yml").as_bytes()).expect("fixture");
    let dto_json = serde_json::to_value(&dto).expect("fixture json");
    require_templates(
        &dto_json,
        &[
            "inputs.*.plugin_config",
            "inputs.*.options.redirect_signing.secret",
            "sources.*.targets.*.curation",
            "provider.*.urls.*",
            "epg_sources.*.url",
        ],
    );
    let (raw, cases) = all_refs(&dto_json, "COMPLETE_SOURCES");
    let dir = tempfile::tempdir().expect("temp dir");
    let file = write_file(&dir, "source.yml", &marked_yaml(&raw, &expected_tree(&dto_json))).await;
    let written = crate::read_sources_file_with_written_sections(&file).expect("written read");
    let resolved = crate::read_sources_file_from_path(&file, true, false, None).await.expect("resolved read");
    let answer = serde_json::to_value(&written).expect("answer json");
    let mut failures = Vec::new();
    check_no_resolved(&answer, "inputs.*.plugin_config", &mut failures);
    check_no_resolved(&answer, "inputs.*.options.redirect_signing.secret", &mut failures);
    let wanted: SourcesConfigDto = serde_json::from_value(answer).expect("answer back to dto");
    crate::save_sources_config(&file.to_string_lossy(), &dir.path().join("backup").to_string_lossy(), &wanted, None)
        .await
        .expect("save");
    let text = tokio::fs::read_to_string(&file).await.expect("saved file");
    let saved: Value = shared::utils::yaml_from_reader(text.as_bytes()).expect("parse saved");
    failures.extend(check_written(&saved, &cases));
    let reread = crate::read_sources_file_from_path(&file, true, false, None).await.expect("reread");
    if serde_json::to_value(&reread).expect("reread json") != serde_json::to_value(&resolved).expect("resolved json") {
        failures.push("resolved reread differs".to_string());
    }
    clear_cases(&cases);
    assert!(failures.is_empty(), "sources completeness failures:\n{}", failures.join("\n"));
}

#[tokio::test]
async fn api_proxy_fixture_leaves_survive_a_save() {
    let dto: ApiProxyConfigDto =
        shared::utils::yaml_from_reader(include_str!("testdata/complete_api_proxy.yml").as_bytes()).expect("fixture");
    let dto_json = serde_json::to_value(&dto).expect("fixture json");
    require_templates(&dto_json, &["user.*.credentials.*.network_access.allowed_countries.*", "credential_generation"]);
    let (raw, cases) = all_refs(&dto_json, "COMPLETE_PROXY");
    let dir = tempfile::tempdir().expect("temp dir");
    let file = write_file(&dir, "api-proxy.yml", &marked_yaml(&raw, &expected_tree(&dto_json))).await;
    let text = tokio::fs::read_to_string(&file).await.expect("refs file");
    let resolved_text = tuliprox_core::utils::resolve_env_var(&text);
    let wanted: ApiProxyConfigDto = shared::utils::yaml_from_reader(resolved_text.as_bytes()).expect("resolved read");
    crate::save_api_proxy_preserving_env(
        &file.to_string_lossy(),
        &dir.path().join("backup").to_string_lossy(),
        &wanted,
    )
    .await
    .expect("save");
    let text = tokio::fs::read_to_string(&file).await.expect("saved file");
    let saved: Value = shared::utils::yaml_from_reader(text.as_bytes()).expect("parse saved");
    let failures = check_written(&saved, &cases);
    clear_cases(&cases);
    assert!(failures.is_empty(), "api-proxy completeness failures:\n{}", failures.join("\n"));
}

fn loaded_plain(value: &str) -> Value {
    let doc = format!("value: {value}\n");
    let mut loaded: Value = shared::utils::yaml_from_reader(doc.as_bytes()).expect("load plain");
    loaded.get_mut("value").map(Value::take).expect("value key")
}

/// The saved token must load back as the entered text: as a string when
/// it was quoted, as the typed YAML value when the file held it plain.
fn check_token(saved_token: &Value, value: &str, quoted: bool) {
    if quoted {
        assert_eq!(saved_token, &Value::String(value.to_string()));
    } else {
        assert!(
            saved_token == &Value::String(value.to_string()) || saved_token == &loaded_plain(value),
            "token {saved_token:?} is neither the text nor its YAML value"
        );
    }
}

fn ref_form(quoted: bool) -> String {
    if quoted {
        "'${env:TP_MATRIX}'".to_string()
    } else {
        "${env:TP_MATRIX}".to_string()
    }
}

async fn config_matrix_case(value: &str, quoted: bool, entered: bool) {
    std::env::set_var("TP_MATRIX", value);
    let token_in_file = if entered { "old-token".to_string() } else { ref_form(quoted) };
    let yaml = format!(
        "api:\n  host: 127.0.0.1\n  port: 8901\nplugins:\n  plugins:\n    - id: demo-plugin\n      settings:\n        token: {token_in_file}\n"
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let file = write_file(&dir, "config.yml", &yaml).await;
    let wanted_json = serde_json::json!({
        "api": {"host": "127.0.0.1", "port": 8901},
        "plugins": {"enabled": true, "plugins": [{"id": "demo-plugin", "settings": {"token": "${env:TP_MATRIX}"}}]},
    });
    let wanted: ConfigDto = serde_json::from_value(wanted_json).expect("wanted dto");
    let cut_secret = value == "secret #1" && !quoted && !entered;
    let result =
        crate::save_main_config(&file.to_string_lossy(), &dir.path().join("backup").to_string_lossy(), &wanted).await;
    let text = tokio::fs::read_to_string(&file).await.expect("saved file");
    if cut_secret {
        let err = result.expect_err("cut secret must be refused");
        assert!(!err.to_string().contains("secret"), "error shows a value: {err}");
        assert_eq!(text, yaml, "file changed on a refused save");
        return;
    }
    result.unwrap_or_else(|err| panic!("value {value:?} quoted={quoted} entered={entered}: {err}"));
    assert!(text.contains("${env:TP_MATRIX}"), "reference lost for {value:?}: {text}");
    let resolved_text = tuliprox_core::utils::resolve_env_var(&text);
    let resolved: Value = shared::utils::yaml_from_reader(resolved_text.as_bytes()).expect("parse resolved");
    check_token(&resolved["plugins"]["plugins"][0]["settings"]["token"], value, quoted || entered);
}

async fn sources_matrix_case(value: &str, quoted: bool, entered: bool) {
    std::env::set_var("TP_SOURCES_MATRIX", value);
    let token_in_file = if entered {
        "old-token".to_string()
    } else if quoted {
        "'${env:TP_SOURCES_MATRIX}'".to_string()
    } else {
        "${env:TP_SOURCES_MATRIX}".to_string()
    };
    let yaml = format!(
        "inputs:\n  - name: alpha\n    type: plugin\n    plugin: demo-plugin\n    plugin_config:\n      token: {token_in_file}\nsources: []\n"
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let file = write_file(&dir, "source.yml", &yaml).await;
    let wanted: SourcesConfigDto = serde_json::from_value(serde_json::json!({
        "inputs": [{"name": "alpha", "type": "plugin", "plugin": "demo-plugin", "plugin_config": {"token": "${env:TP_SOURCES_MATRIX}"}}],
        "sources": [],
    }))
    .expect("wanted dto");
    let cut_secret = value == "secret #1" && !quoted && !entered;
    let result = crate::save_sources_config(
        &file.to_string_lossy(),
        &dir.path().join("backup").to_string_lossy(),
        &wanted,
        None,
    )
    .await;
    let text = tokio::fs::read_to_string(&file).await.expect("saved file");
    if cut_secret {
        let err = result.expect_err("cut secret must be refused");
        assert!(!err.to_string().contains("secret"), "error shows a value: {err}");
        assert_eq!(text, yaml, "file changed on a refused save");
        return;
    }
    result.unwrap_or_else(|err| panic!("value {value:?} quoted={quoted} entered={entered}: {err}"));
    assert!(text.contains("${env:TP_SOURCES_MATRIX}"), "reference lost for {value:?}: {text}");
    let resolved_text = tuliprox_core::utils::resolve_env_var(&text);
    let resolved: Value = shared::utils::yaml_from_reader(resolved_text.as_bytes()).expect("parse resolved");
    check_token(&resolved["inputs"][0]["plugin_config"]["token"], value, quoted || entered);
}

#[tokio::test]
async fn special_values_keep_their_reference_in_settings_and_plugin_config() {
    for value in ["k: v", "secret #1", "a\"b", "a\\b", "123456", "true", "", "[1, 2]"] {
        config_matrix_case(value, true, false).await;
        sources_matrix_case(value, true, false).await;
        config_matrix_case(value, false, true).await;
        sources_matrix_case(value, false, true).await;
        if value != "k: v" {
            config_matrix_case(value, false, false).await;
            sources_matrix_case(value, false, false).await;
        }
    }
    std::env::remove_var("TP_MATRIX");
    std::env::remove_var("TP_SOURCES_MATRIX");
}

#[test]
fn a_block_scalar_keeps_its_last_newline_when_put_back() {
    std::env::set_var("TP_BLOCK", "a");
    let scalar = super::block_style("${env:TP_BLOCK}\n\n").expect("block style");
    assert!(scalar.starts_with("|+"), "{scalar}");
    let built = format!("token: {}\nother: x\n", super::env_scalar_token(0));
    let text = super::replace_env_scalars(&built, &[scalar]);
    let resolved_text = tuliprox_core::utils::resolve_env_var(&text);
    let parsed: Value = shared::utils::yaml_from_reader(resolved_text.as_bytes()).expect("parse");
    assert_eq!(parsed["token"], Value::String("a\n\n".to_string()), "{text}");
    std::env::remove_var("TP_BLOCK");
}

#[tokio::test]
async fn trusted_proxies_keep_file_and_new_references_on_save() {
    std::env::set_var("TPF1_CORP", "10.0.0.2");
    std::env::set_var("TPF1_NEW", "10.0.0.1/32");
    let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  trusted_proxies:\n    - 10.0.0.1/32\n    - ${env:TPF1_CORP}\n";
    let dir = tempfile::tempdir().expect("temp dir");
    let file = write_file(&dir, "config.yml", yaml).await;
    let wanted: ConfigDto = serde_json::from_value(serde_json::json!({
        "api": {"host": "127.0.0.1", "port": 8901},
        "reverse_proxy": {
            "rewrite_secret": "00112233445566778899aabbccddeeff",
            "trusted_proxies": ["${env:TPF1_NEW}", "10.0.0.2/32"]
        }
    }))
    .expect("wanted dto");
    crate::save_main_config(&file.to_string_lossy(), &dir.path().join("backup").to_string_lossy(), &wanted)
        .await
        .expect("save");
    let text = tokio::fs::read_to_string(&file).await.expect("saved file");
    assert!(text.contains("${env:TPF1_CORP}"), "file reference lost: {text}");
    assert!(text.contains("${env:TPF1_NEW}"), "new reference lost: {text}");
    assert!(!text.contains("10.0.0.2/32"), "resolved corp entry written: {text}");
    assert!(!text.contains("10.0.0.1/32"), "resolved new entry written: {text}");
    std::env::remove_var("TPF1_CORP");
    std::env::remove_var("TPF1_NEW");
}

#[tokio::test]
async fn quoted_plugin_settings_reference_keeps_its_quotes_on_save() {
    std::env::set_var("TPF3_TOKEN", "123456");
    for quote in ['\'', '"'] {
        let yaml = format!(
            "api:\n  host: 127.0.0.1\n  port: 8901\nplugins:\n  plugins:\n    - id: demo-plugin\n      settings:\n        token: {quote}${{env:TPF3_TOKEN}}{quote}\n"
        );
        let dir = tempfile::tempdir().expect("temp dir");
        let file = write_file(&dir, "config.yml", &yaml).await;
        let wanted: ConfigDto = serde_json::from_value(serde_json::json!({
            "api": {"host": "127.0.0.1", "port": 8902},
            "plugins": {"enabled": true, "plugins": [{"id": "demo-plugin", "settings": {"token": "${env:TPF3_TOKEN}"}}]}
        }))
        .expect("wanted dto");
        crate::save_main_config(&file.to_string_lossy(), &dir.path().join("backup").to_string_lossy(), &wanted)
            .await
            .expect("save");
        let text = tokio::fs::read_to_string(&file).await.expect("saved file");
        let kept = format!("token: {quote}${{env:TPF3_TOKEN}}{quote}");
        assert!(text.contains(&kept), "quotes changed for {quote:?}: {text}");
    }
    std::env::remove_var("TPF3_TOKEN");
}

#[tokio::test]
async fn quoted_plugin_config_and_signing_references_keep_their_quotes_on_save() {
    std::env::set_var("TPF3_SRC", "123456");
    std::env::set_var("TPF3_SIGN", "123456");
    for quote in ['\'', '"'] {
        let yaml = format!(
            "inputs:\n  - name: alpha\n    type: plugin\n    plugin: demo-plugin\n    plugin_config:\n      token: {quote}${{env:TPF3_SRC}}{quote}\n      mode: old\n    options:\n      redirect_signing:\n        secret: {quote}${{env:TPF3_SIGN}}{quote}\nsources: []\n"
        );
        let dir = tempfile::tempdir().expect("temp dir");
        let file = write_file(&dir, "source.yml", &yaml).await;
        let wanted: SourcesConfigDto = serde_json::from_value(serde_json::json!({
            "inputs": [{
                "name": "alpha", "type": "plugin", "plugin": "demo-plugin",
                "plugin_config": {"token": "${env:TPF3_SRC}", "mode": "new"},
                "options": {"redirect_signing": {"secret": "${env:TPF3_SIGN}"}}
            }],
            "sources": []
        }))
        .expect("wanted dto");
        crate::save_sources_config(
            &file.to_string_lossy(),
            &dir.path().join("backup").to_string_lossy(),
            &wanted,
            None,
        )
        .await
        .expect("save");
        let text = tokio::fs::read_to_string(&file).await.expect("saved file");
        let kept_token = format!("token: {quote}${{env:TPF3_SRC}}{quote}");
        let kept_secret = format!("secret: {quote}${{env:TPF3_SIGN}}{quote}");
        assert!(text.contains(&kept_token), "plugin_config quotes changed for {quote:?}: {text}");
        assert!(text.contains(&kept_secret), "signing secret quotes changed for {quote:?}: {text}");
    }
    std::env::remove_var("TPF3_SRC");
    std::env::remove_var("TPF3_SIGN");
}

#[test]
fn a_quoted_reference_in_a_shrunken_list_keeps_its_quotes() {
    std::env::set_var("TPF3_LIST", "de");
    let file = "codes: ['${env:TPF3_LIST}', 'DE', 'de']";
    let mut raw = serde_json::json!(["${env:TPF3_LIST}", "DE", "de"]);
    super::mark_env_scalars(&mut raw, &serde_json::json!(["de", "DE", "de"]), file);
    let mut target = serde_json::json!(["${env:TPF3_LIST}", "AT"]);
    let wanted = target.clone();
    super::keep_env_references(&mut target, &raw, &serde_json::json!(["de", "DE"]), &wanted, &[]);
    let expected = serde_json::json!(format!("{}'${{env:TPF3_LIST}}'", super::ENV_SCALAR_MARK));
    assert_eq!(target[0], expected, "quoted reference changed in shrunken list: {target}");
    std::env::remove_var("TPF3_LIST");
}

#[tokio::test]
async fn a_default_object_with_a_reference_survives_a_main_save() {
    std::env::set_var("TPF4_CSR", "true");
    let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\ncustom_stream_response:\n  enabled: ${env:TPF4_CSR}\n";
    let dir = tempfile::tempdir().expect("temp dir");
    let file = write_file(&dir, "config.yml", yaml).await;
    let wanted: ConfigDto = serde_json::from_value(serde_json::json!({
        "api": {"host": "127.0.0.1", "port": 8902}
    }))
    .expect("wanted dto");
    crate::save_main_config(&file.to_string_lossy(), &dir.path().join("backup").to_string_lossy(), &wanted)
        .await
        .expect("save");
    let text = tokio::fs::read_to_string(&file).await.expect("saved file");
    assert!(text.contains("custom_stream_response:"), "default object deleted: {text}");
    assert!(text.contains("${env:TPF4_CSR}"), "reference deleted: {text}");
    let saved: Value = shared::utils::yaml_from_reader(text.as_bytes()).expect("parse saved");
    let keys: Vec<&str> =
        saved["custom_stream_response"].as_object().expect("object").keys().map(String::as_str).collect();
    assert_eq!(keys, ["enabled"], "defaults the file did not name were added: {text}");
    std::env::remove_var("TPF4_CSR");
}

#[tokio::test]
async fn a_default_object_with_a_reference_survives_an_api_proxy_save() {
    // An empty resolved length is the omitted default form of the field.
    std::env::set_var("TPF4_PASS", "");
    let yaml = "server:\n  - name: main\n    protocol: http\n    host: 127.0.0.1\n    timezone: UTC\n    message: Welcome test\ncredential_generation:\n  password:\n    length: ${env:TPF4_PASS}\n";
    let dir = tempfile::tempdir().expect("temp dir");
    let file = write_file(&dir, "api-proxy.yml", yaml).await;
    let resolved_text = tuliprox_core::utils::resolve_env_var(yaml);
    let mut wanted: ApiProxyConfigDto =
        shared::utils::yaml_from_reader(resolved_text.as_bytes()).expect("resolved read");
    wanted.auth_error_status = 401;
    crate::save_api_proxy_preserving_env(
        &file.to_string_lossy(),
        &dir.path().join("backup").to_string_lossy(),
        &wanted,
    )
    .await
    .expect("save");
    let text = tokio::fs::read_to_string(&file).await.expect("saved file");
    assert!(text.contains("credential_generation:"), "default object deleted: {text}");
    assert!(text.contains("${env:TPF4_PASS}"), "reference deleted: {text}");
    let saved: Value = shared::utils::yaml_from_reader(text.as_bytes()).expect("parse saved");
    let keys: Vec<&str> =
        saved["credential_generation"]["password"].as_object().expect("object").keys().map(String::as_str).collect();
    assert_eq!(keys, ["length"], "defaults the file did not name were added: {text}");
    std::env::remove_var("TPF4_PASS");
}

fn two_trakt_sources_yaml(first_key: &str, second_key: &str) -> String {
    format!(
        "inputs:\n  - name: alpha\n    type: m3u\n    url: http://alpha.example/a.m3u\n  - name: beta\n    type: m3u\n    url: http://beta.example/b.m3u\nsources:\n  - inputs: [alpha]\n    targets:\n      - name: first\n        filter: Group = \"News\"\n        curation:\n          trakt:\n            api:\n              key: {first_key}\n            lists:\n              - user: alice\n                list_slug: mine\n                content_type: both\n        output:\n          - type: m3u\n  - inputs: [beta]\n    targets:\n      - name: second\n        filter: Group = \"Sports\"\n        curation:\n          trakt:\n            api:\n              key: {second_key}\n            lists:\n              - user: bob\n                list_slug: mine\n                content_type: both\n        output:\n          - type: m3u\n"
    )
}

fn resolved_trakt_sources(yaml: &str) -> SourcesConfigDto {
    let resolved = tuliprox_core::utils::resolve_env_var(yaml);
    shared::utils::yaml_from_reader(resolved.as_bytes()).expect("resolved sources")
}

#[tokio::test]
async fn two_edited_sources_keep_both_trakt_references() {
    std::env::set_var("PAIR_TRAKT_KEY", "trakt-pair-secret");
    let yaml = two_trakt_sources_yaml("${env:PAIR_TRAKT_KEY}", "${env:PAIR_TRAKT_KEY}");
    let dir = tempfile::tempdir().expect("temp dir");
    let file = write_file(&dir, "source.yml", &yaml).await;
    let mut wanted = resolved_trakt_sources(&yaml);
    wanted.sources[0].targets[0].filter.processing = Some("Group = \"Movies\"".to_string());
    wanted.sources[1].targets[0].filter.processing = Some("Group = \"Docs\"".to_string());
    crate::save_sources_config(&file.to_string_lossy(), &dir.path().join("backup").to_string_lossy(), &wanted, None)
        .await
        .expect("save");
    let text = tokio::fs::read_to_string(&file).await.expect("saved file");
    assert_eq!(text.matches("${env:PAIR_TRAKT_KEY}").count(), 2, "both references kept: {text}");
    assert!(!text.contains("trakt-pair-secret"), "resolved secret written: {text}");
    std::env::remove_var("PAIR_TRAKT_KEY");
}

/// Swaps the two sources, edits one of them and saves; answers the written keys and the file.
async fn save_swapped_sources(prefix: &str, first: &str, second: &str) -> (Value, Value, String) {
    let (name_a, name_b) = (format!("{prefix}_A"), format!("{prefix}_B"));
    std::env::set_var(&name_a, first);
    std::env::set_var(&name_b, second);
    let yaml = two_trakt_sources_yaml(&format!("${{env:{name_a}}}"), &format!("${{env:{name_b}}}"));
    let dir = tempfile::tempdir().expect("temp dir");
    let file = write_file(&dir, "source.yml", &yaml).await;
    let mut wanted = resolved_trakt_sources(&yaml);
    wanted.sources.swap(0, 1);
    wanted.sources[0].targets[0].filter.processing = Some("Group = \"Docs\"".to_string());
    crate::save_sources_config(&file.to_string_lossy(), &dir.path().join("backup").to_string_lossy(), &wanted, None)
        .await
        .expect("save");
    let text = tokio::fs::read_to_string(&file).await.expect("saved file");
    let mut saved: Value = shared::utils::yaml_from_reader(text.as_bytes()).expect("parse saved");
    let mut key = |index: usize| saved["sources"][index]["targets"][0]["curation"]["trakt"]["api"]["api_key"].take();
    let keys = (key(0), key(1));
    std::env::remove_var(&name_a);
    std::env::remove_var(&name_b);
    (keys.0, keys.1, text)
}

#[tokio::test]
async fn swapped_sources_keep_their_own_trakt_reference() {
    let (first, second, text) = save_swapped_sources("SWAP_TRAKT", "trakt-a-secret", "trakt-b-secret").await;
    assert_eq!(first, "${env:SWAP_TRAKT_B}", "{text}");
    assert_eq!(second, "${env:SWAP_TRAKT_A}", "{text}");
    assert!(!text.contains("-secret"), "resolved secret written: {text}");
}

#[tokio::test]
async fn swapped_sources_with_the_same_key_value_keep_their_own_reference() {
    let (first, second, text) = save_swapped_sources("SAME_TRAKT", "trakt-same", "trakt-same").await;
    assert_eq!(first, "${env:SAME_TRAKT_B}", "{text}");
    assert_eq!(second, "${env:SAME_TRAKT_A}", "{text}");
}

/// Edits the two sources and saves; the written keys must be the references `keys` in this order.
async fn check_edited_sources(prefix: &str, edit: fn(&mut SourcesConfigDto), keys: [&str; 2]) {
    let names = [format!("{prefix}_A"), format!("{prefix}_B")];
    std::env::set_var(&names[0], "trakt-a-secret");
    std::env::set_var(&names[1], "trakt-b-secret");
    let yaml = two_trakt_sources_yaml(&format!("${{env:{}}}", names[0]), &format!("${{env:{}}}", names[1]));
    let dir = tempfile::tempdir().expect("temp dir");
    let file = write_file(&dir, "source.yml", &yaml).await;
    let mut wanted = resolved_trakt_sources(&yaml);
    edit(&mut wanted);
    crate::save_sources_config(&file.to_string_lossy(), &dir.path().join("backup").to_string_lossy(), &wanted, None)
        .await
        .expect("save");
    let text = tokio::fs::read_to_string(&file).await.expect("saved file");
    let saved: Value = shared::utils::yaml_from_reader(text.as_bytes()).expect("parse saved");
    for (index, key) in keys.iter().enumerate() {
        let written = &saved["sources"][index]["targets"][0]["curation"]["trakt"]["api"]["api_key"];
        assert_eq!(written, &format!("${{env:{prefix}_{key}}}"), "source {index}: {text}");
    }
    for name in &names {
        std::env::remove_var(name);
    }
}

fn exchange_inputs(sources: &mut SourcesConfigDto) {
    let first = std::mem::take(&mut sources.sources[0].inputs);
    sources.sources[0].inputs = std::mem::replace(&mut sources.sources[1].inputs, first);
}

fn exchange_target_names(sources: &mut SourcesConfigDto) {
    sources.sources[0].targets[0].name = "second".to_string();
    sources.sources[1].targets[0].name = "first".to_string();
}

fn exchange_inputs_and_names(sources: &mut SourcesConfigDto) {
    exchange_inputs(sources);
    exchange_target_names(sources);
}

#[tokio::test]
async fn sources_with_exchanged_parts_keep_every_reference() {
    check_edited_sources("NAMES_TRAKT", exchange_target_names, ["A", "B"]).await;
    check_edited_sources("INPUTS_TRAKT", exchange_inputs, ["A", "B"]).await;
    check_edited_sources("BOTH_TRAKT", exchange_inputs_and_names, ["A", "B"]).await;
}

/// Reads plans with references the way the web UI gets them, edits them and saves; answers the file.
async fn save_edited_plans(yaml: &str, edit: fn(&mut PlansConfigDto)) -> String {
    let dir = tempfile::tempdir().expect("temp dir");
    let file = write_file(&dir, "plans.yml", yaml).await;
    let file_text = file.to_string_lossy();
    let mut wanted = crate::read_plans_file(&file_text, true).expect("read plans").expect("plans");
    edit(&mut wanted);
    crate::save_plans(&file_text, &dir.path().join("backup").to_string_lossy(), &wanted).await.expect("save");
    tokio::fs::read_to_string(&file).await.expect("saved file")
}

#[tokio::test]
async fn a_plans_save_keeps_the_references_of_unchanged_values() {
    std::env::set_var("PLANS_GOLD_NAME", "gold");
    std::env::set_var("PLANS_GOLD_CONNECTIONS", "3");
    std::env::set_var("PLANS_SILVER_CONNECTIONS", "2");
    let yaml = "plans:\n  - name: ${env:PLANS_GOLD_NAME}\n    max_connections: ${env:PLANS_GOLD_CONNECTIONS}\n  - name: silver\n    max_connections: ${env:PLANS_SILVER_CONNECTIONS}\n";
    let text = save_edited_plans(yaml, |plans| {
        plans.plans.swap(0, 1);
        plans.plans[0].max_connections = 5;
    })
    .await;
    assert!(text.contains("${env:PLANS_GOLD_NAME}"), "{text}");
    assert!(text.contains("max_connections: ${env:PLANS_GOLD_CONNECTIONS}"), "{text}");
    assert!(text.contains("max_connections: 5"), "{text}");
    assert!(!text.contains("PLANS_SILVER_CONNECTIONS"), "a changed value kept its reference: {text}");
    for name in ["PLANS_GOLD_NAME", "PLANS_GOLD_CONNECTIONS", "PLANS_SILVER_CONNECTIONS"] {
        std::env::remove_var(name);
    }
}

#[tokio::test]
async fn unchanged_literal_in_source_wins_over_other_source_reference() {
    std::env::set_var("LIT_VS_REF_TRAKT", "shared-trakt-secret");
    let yaml = two_trakt_sources_yaml("shared-trakt-secret", "${env:LIT_VS_REF_TRAKT}");
    let dir = tempfile::tempdir().expect("temp dir");
    let file = write_file(&dir, "source.yml", &yaml).await;
    let mut wanted = resolved_trakt_sources(&yaml);
    wanted.sources[0].targets[0].filter.processing = Some("Group = \"Movies\"".to_string());
    crate::save_sources_config(&file.to_string_lossy(), &dir.path().join("backup").to_string_lossy(), &wanted, None)
        .await
        .expect("save");
    let text = tokio::fs::read_to_string(&file).await.expect("saved file");
    let saved: Value = shared::utils::yaml_from_reader(text.as_bytes()).expect("parse saved");
    assert_eq!(
        saved["sources"][0]["targets"][0]["curation"]["trakt"]["api"]["api_key"], "shared-trakt-secret",
        "other source reference overwrote unchanged literal: {text}"
    );
    assert_eq!(
        saved["sources"][1]["targets"][0]["curation"]["trakt"]["api"]["api_key"], "${env:LIT_VS_REF_TRAKT}",
        "other source lost its reference: {text}"
    );
    std::env::remove_var("LIT_VS_REF_TRAKT");
}

#[tokio::test]
async fn block_scalar_on_first_key_of_list_item_indents_under_the_key() {
    std::env::set_var("TP_FIRST_KEY_BLOCK", "gold");
    let yaml = "plans:\n  - name: |-\n      ${env:TP_FIRST_KEY_BLOCK}\n    max_connections: 2\n";
    let text = save_edited_plans(yaml, |plans| {
        plans.plans[0].max_connections = 5;
    })
    .await;
    let resolved_text = tuliprox_core::utils::resolve_env_var(&text);
    let parsed: Value = shared::utils::yaml_from_reader(resolved_text.as_bytes()).expect("parse saved yaml");
    assert_eq!(parsed["plans"][0]["name"], Value::String("gold".to_string()), "{text}");
    assert_eq!(parsed["plans"][0]["max_connections"], Value::Number(5.into()), "{text}");
    std::env::remove_var("TP_FIRST_KEY_BLOCK");
}

#[tokio::test]
async fn unrelated_block_scalar_elsewhere_does_not_change_reference_quotes() {
    std::env::set_var("TP_UNRELATED_BLOCK_TOKEN", "123456");
    let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\ndefault_user_agent: |-\n  Mozilla/5.0\nplugins:\n  plugins:\n    - id: demo-plugin\n      settings:\n        token: \"${env:TP_UNRELATED_BLOCK_TOKEN}\"\n";
    let dir = tempfile::tempdir().expect("temp dir");
    let file = write_file(&dir, "config.yml", yaml).await;
    let resolved_text = tuliprox_core::utils::resolve_env_var(yaml);
    let mut wanted: ConfigDto = shared::utils::yaml_from_reader(resolved_text.as_bytes()).expect("wanted dto");
    wanted.prepare(false).expect("prepare");
    crate::save_main_config(&file.to_string_lossy(), &dir.path().join("backup").to_string_lossy(), &wanted)
        .await
        .expect("save");
    let text = tokio::fs::read_to_string(&file).await.expect("saved file");
    assert!(
        text.contains("token: \"${env:TP_UNRELATED_BLOCK_TOKEN}\""),
        "unrelated block scalar changed token quotes: {text}"
    );
    std::env::remove_var("TP_UNRELATED_BLOCK_TOKEN");
}

#[tokio::test]
async fn a_literal_keeps_its_text_when_the_target_before_it_is_deleted() {
    std::env::set_var("SHIFT_VS_REF_TRAKT", "shared-shift-secret");
    let yaml = two_trakt_sources_yaml("shared-shift-secret", "${env:SHIFT_VS_REF_TRAKT}").replacen(
        "    targets:\n",
        "    targets:\n      - name: zero\n        filter: Group = \"Kids\"\n        output:\n          - type: m3u\n",
        1,
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let file = write_file(&dir, "source.yml", &yaml).await;
    let mut wanted = resolved_trakt_sources(&yaml);
    assert_eq!(wanted.sources[0].targets.remove(0).name, "zero");
    crate::save_sources_config(&file.to_string_lossy(), &dir.path().join("backup").to_string_lossy(), &wanted, None)
        .await
        .expect("save");
    let text = tokio::fs::read_to_string(&file).await.expect("saved file");
    let saved: Value = shared::utils::yaml_from_reader(text.as_bytes()).expect("parse saved");
    let key = |source: usize| saved["sources"][source]["targets"][0]["curation"]["trakt"]["api"]["api_key"].clone();
    assert_eq!(key(0), "shared-shift-secret", "{text}");
    assert_eq!(key(1), "${env:SHIFT_VS_REF_TRAKT}", "{text}");
    std::env::remove_var("SHIFT_VS_REF_TRAKT");
}
