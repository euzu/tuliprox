pub mod config_blocks_move;
mod env_references;
pub mod epg_source_move;
pub mod runtime_config_report;
pub mod source_patch;

use arc_swap::{ArcSwap, ArcSwapAny};
use chrono::Local;
#[cfg(test)]
pub(crate) use env_references::mark_env_scalars;
pub(crate) use env_references::{
    has_unmarkable_env_scalar, keep_env_references, mark_remaining_user_refs, replace_env_scalars, take_env_scalars,
    yaml_error_without_content, ENV_SCALAR_MARK, ENV_SCALAR_TOKEN,
};
use log::{error, info, warn};
use serde::Serialize;
use serde_json::Value;
use shared::{
    concat_string,
    defaults::{generate_default_access_secret, generate_default_encrypt_secret, TEMPLATE_FILE},
    error::TuliproxError,
    foundation::prepare_templates,
    model::{
        ApiProxyConfigDto, AppConfigDto, ConfigDto, ConfigInputAliasDto, ConfigPaths, HdHomeRunDeviceOverview,
        InputType, PatternTemplate, PlansConfigDto, Prepare, SourcesConfigDto, TargetUserDto, TemplateDefinitionDto,
        UserPlanDto,
    },
    utils::PROVIDER_SCHEME_PREFIX,
};
use std::{
    collections::{HashMap, HashSet},
    io::Cursor,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, PoisonError},
};
use tokio::fs;
use tuliprox_core::{
    model::{
        ApiProxyConfig, AppConfig, Config, FailoverOverrides, MediaToolCapabilities, SourcesConfig, TargetUser,
        UserPlan,
    },
    utils,
    utils::{
        config_file_reader, exit, file_exists_async, open_file, read_mappings_file_unprepared, read_templates_file,
        request::is_uri, resolve_env_var, resolve_failover_path, FailoverSource, FileLockManager,
    },
};
use tuliprox_repository::{
    backup_api_user_db_file, csv_read_inputs, csv_write_inputs, get_api_user_db_path, is_csv_file, load_api_user,
    load_failover_overrides, merge_api_user, store_api_user,
};
use url::Url;

/// Options controlling how configuration files are parsed.
///
/// Prefer constructing this struct over passing individual `bool` literals to
/// `read_config_file`, `read_sources_file_from_path`, etc. — bare `true`/`false`
/// arguments at call sites are hard to read without an IDE hover.
///
/// # Example
/// ```ignore
/// // Before (opaque):
/// read_sources_file_from_path(&path, true, true, hdhr).await?;
///
/// // After (self-documenting):
/// let opts = ReadConfigOptions::resolve_and_compute();
/// read_sources_file_from_path(&path, opts.resolve_env, opts.include_computed, hdhr).await?;
/// ```
#[derive(Debug, Clone, Copy)]
pub struct ReadConfigOptions {
    // When `true`, `${ENV_VAR}` placeholders in config files are expanded.
    pub resolve_env: bool,
    // When `true`, computed / derived fields (e.g. auto EPG URLs) are filled in.
    pub include_computed: bool,
}

impl ReadConfigOptions {
    // Expand environment variables and include all computed fields — the typical
    // production default.
    #[must_use]
    pub const fn resolve_and_compute() -> Self { Self { resolve_env: true, include_computed: true } }

    // Parse the raw YAML without any variable expansion or computed fields —
    // useful when you need the literal, unexpanded content (e.g. before saving).
    #[must_use]
    pub const fn raw() -> Self { Self { resolve_env: false, include_computed: false } }
}

pub struct PreparedTemplateBundle {
    pub definition: Option<TemplateDefinitionDto>,
    pub prepared: Option<Vec<PatternTemplate>>,
    pub files_used: Option<Vec<String>>,
}

// `Read`-Trait for Either

pub async fn read_api_proxy_config(
    config: &AppConfig,
    resolve_env: bool,
) -> Result<Option<ApiProxyConfig>, TuliproxError> {
    read_api_proxy_config_inner(config, resolve_env, false).await
}

/// User DB content of one read. `load_error` carries a failed load of
/// an existing DB so strict reads can refuse it instead of publishing
/// a user list that silently lost the DB users.
struct StoredUsers {
    users: Vec<TargetUser>,
    db_exists: bool,
    load_error: Option<String>,
}

/// Reads the user DB once for a config read. A missing DB reads as
/// empty; a failed load is logged and reported in `load_error`.
async fn read_stored_users(cfg: &AppConfig) -> StoredUsers {
    let db_path = get_api_user_db_path(cfg);
    if !file_exists_async(&db_path).await {
        return StoredUsers { users: Vec::new(), db_exists: false, load_error: None };
    }
    match load_api_user(cfg).await {
        Ok(users) => StoredUsers { users, db_exists: true, load_error: None },
        Err(err) => {
            let message = format!("Failed to load user db {}: {err}", db_path.display());
            error!("{message}");
            StoredUsers { users: Vec::new(), db_exists: true, load_error: Some(message) }
        }
    }
}

/// Builds the merged YAML + user DB candidate with the migration
/// rules. With the user DB active the stores merge by username and
/// the YAML entry wins; with file users a DB credential joins only
/// its own target and loses to the same username in that target.
/// When both stores hold the same account, an existing music id
/// from either side wins: a row without an id never overwrites the
/// id the other store already has. The DB merge keeps a stored id
/// by username alone, so in DB mode the candidate looks the id up
/// by username too; in file mode the lookup stays per target.
pub fn merged_user_candidate(users: &[TargetUser], stored_users: &[TargetUser], use_user_db: bool) -> Vec<TargetUser> {
    let mut candidate = users.to_vec();
    if use_user_db {
        let known: HashSet<&str> =
            users.iter().flat_map(|target| target.credentials.iter().map(|cred| cred.username.as_str())).collect();
        for stored in stored_users {
            for credential in &stored.credentials {
                if known.contains(credential.username.as_str()) {
                    continue;
                }
                if let Some(target_user) = candidate.iter_mut().find(|target| target.target == stored.target) {
                    target_user.credentials.push(credential.clone());
                } else {
                    candidate.push(TargetUser { target: stored.target.clone(), credentials: vec![credential.clone()] });
                }
            }
        }
    } else {
        for stored in stored_users {
            if let Some(target_user) = candidate.iter_mut().find(|target| target.target == stored.target) {
                for credential in &stored.credentials {
                    if !target_user.credentials.iter().any(|existing| existing.username == credential.username) {
                        target_user.credentials.push(credential.clone());
                    }
                }
            } else {
                candidate.push(stored.clone());
            }
        }
    }
    let mut stored_ids_by_username: HashMap<&str, String> = HashMap::new();
    let mut stored_ids_by_target: HashMap<(&str, &str), String> = HashMap::new();
    for target in stored_users {
        for cred in &target.credentials {
            if let Some(music_id) = cred.normalized_music_id() {
                stored_ids_by_username.entry(cred.username.as_str()).or_insert_with(|| music_id.clone());
                stored_ids_by_target.insert((target.target.as_str(), cred.username.as_str()), music_id);
            }
        }
    }
    for target_user in &mut candidate {
        for credential in &mut target_user.credentials {
            if credential.normalized_music_id().is_none() {
                let stored_id = if use_user_db {
                    stored_ids_by_username.get(credential.username.as_str())
                } else {
                    stored_ids_by_target.get(&(target_user.target.as_str(), credential.username.as_str()))
                };
                if let Some(music_id) = stored_id {
                    Arc::make_mut(credential).music_id = Some(music_id.clone());
                }
            }
        }
    }
    candidate
}

/// First username of a duplicated music password in the candidate,
/// in encounter order.
fn duplicate_music_password_username(users: &[TargetUser]) -> Option<String> {
    let mut passwords: HashSet<&str> = HashSet::new();
    for target_user in users {
        for user in &target_user.credentials {
            if let Some(password) = user.subsonic_password.as_deref().map(str::trim).filter(|value| !value.is_empty()) {
                if !passwords.insert(password) {
                    return Some(user.username.clone());
                }
            }
        }
    }
    None
}

/// First username whose music state key another account already
/// carries in the candidate, in encounter order. Only accounts with
/// a music id have a key.
fn duplicate_music_key_username(users: &[TargetUser]) -> Option<String> {
    let duplicates = tuliprox_core::model::duplicate_music_state_keys(users);
    if duplicates.is_empty() {
        return None;
    }
    let mut seen: HashSet<String> = HashSet::new();
    for target_user in users {
        for user in &target_user.credentials {
            let Some(key) = user.music_state_key() else { continue };
            if duplicates.contains_key(&key) && !seen.insert(key.clone()) {
                return Some(user.username.clone());
            }
            seen.insert(key);
        }
    }
    None
}

/// Startup load: an existing duplicate music password is kept (and logged
/// by the publish step) instead of failing the start. Reloads and saves
/// stay strict through `read_api_proxy_config`.
pub async fn read_api_proxy_config_at_startup(
    config: &AppConfig,
    resolve_env: bool,
) -> Result<Option<ApiProxyConfig>, TuliproxError> {
    read_api_proxy_config_inner(config, resolve_env, true).await
}

async fn read_api_proxy_config_inner(
    config: &AppConfig,
    resolve_env: bool,
    allow_duplicate_subsonic_passwords: bool,
) -> Result<Option<ApiProxyConfig>, TuliproxError> {
    let paths = config.paths.load();
    let api_proxy_file_path = paths.api_proxy_file_path.as_str();
    let templates = read_user_filter_templates(config).await?;
    let api_proxy_dto = if allow_duplicate_subsonic_passwords {
        read_api_proxy_file_inner(api_proxy_file_path, resolve_env, templates.as_deref(), true)?
    } else {
        read_api_proxy_file_with_templates(api_proxy_file_path, resolve_env, templates.as_deref())?
    };
    if let Some(api_proxy_dto) = api_proxy_dto {
        let mut errors = vec![];
        let mut api_proxy = ApiProxyConfig::from_dto_with_templates(&api_proxy_dto, templates.map(Arc::from));
        // The DB read and the merged credential check run before any
        // file write. A strict read refuses an unreadable DB and a
        // duplicate in the candidate the migration would persist:
        // both keep the current snapshot and both stores untouched.
        let stored_users = read_stored_users(config).await;
        if !allow_duplicate_subsonic_passwords {
            if let Some(message) = &stored_users.load_error {
                return Err(TuliproxError::ConfigApiProxy(message.clone()));
            }
        }
        let candidate = merged_user_candidate(&api_proxy.user, &stored_users.users, api_proxy.use_user_db);
        if !allow_duplicate_subsonic_passwords {
            if let Some(username) = duplicate_music_password_username(&candidate) {
                return Err(TuliproxError::ConfigApiProxy(format!(
                    "Non unique subsonic_password found for user {username}"
                )));
            }
            if let Some(username) = duplicate_music_key_username(&candidate) {
                return Err(TuliproxError::ConfigApiProxy(format!("Non unique music_id found for user {username}")));
            }
        }
        apply_authoritative_plans(config, &mut api_proxy, resolve_env).await;
        let complete = migrate_api_user_loaded(&mut api_proxy, config, &mut errors, &stored_users, candidate).await;
        // Startup only: a strict reload assigns no missing ids and
        // moves no music state files, though it may still write
        // other config files (for example a migrated plans.yml).
        // A hand-written account added later stays without a music
        // id (and without music state access) until the next
        // restart or an API save. An incomplete list
        // (unreadable user DB, failed merge) skips the migration.
        if allow_duplicate_subsonic_passwords && complete {
            migrate_music_ids(config, &mut api_proxy).await;
        }
        if !errors.is_empty() {
            for error in errors {
                error!("{error}");
            }
        }
        Ok(Some(api_proxy))
    } else {
        warn!("can't read api_proxy_config file: {api_proxy_file_path}");
        Ok(None)
    }
}

/// Parses the sources file with optional `${env:...}` resolution,
/// without preparing it. Callers that only need raw fields, such as
/// input directory selections, use this so unrelated prepare rules
/// (for example templates that live in `template.yml`) do not reject
/// an otherwise valid read.
pub async fn parse_sources_file_from_path(
    sources_file: &Path,
    resolve_env: bool,
) -> Result<SourcesConfigDto, TuliproxError> {
    parse_sources_file_with_revision(sources_file, resolve_env).await.map(|(sources, _)| sources)
}

const SIGNING_KEY: &[u8] = b"redirect_signing";

/// A signing secret can also name a file. A reference stays a reference here, so the value behind it
/// is always taken as the secret itself, also when it starts with a slash. `written` is untyped: before
/// the references are resolved, a number in the file can still be a text.
fn keep_signing_secret_references(resolved: &mut SourcesConfigDto, written: &Value) {
    let Some(written) = written.get("inputs").and_then(Value::as_array) else { return };
    for (input, written) in resolved.inputs.iter_mut().zip(written) {
        let secret = written.pointer("/options/redirect_signing/secret").and_then(Value::as_str);
        let signing = input.options.as_mut().and_then(|options| options.redirect_signing.as_mut());
        if let (Some(secret), Some(signing)) = (secret.filter(|s| shared::model::is_env_reference(s)), signing) {
            signing.secret = secret.to_string();
        }
    }
}

/// Parses the sources file and returns the revision of exactly the bytes that were parsed.
async fn parse_sources_file_with_revision(
    sources_file: &Path,
    resolve_env: bool,
) -> Result<(SourcesConfigDto, blake3::Hash), TuliproxError> {
    let read_error = |err: &dyn std::fmt::Display| {
        TuliproxError::ConfigSource(format!("Can't read the sources-config file: {}: {err}", sources_file.display()))
    };
    let content = fs::read(sources_file).await.map_err(|err| read_error(&err))?;
    let revision = blake3::hash(&content);
    if content.iter().all(u8::is_ascii_whitespace) {
        return Ok((SourcesConfigDto::default(), revision));
    }
    let parsed = tokio::task::spawn_blocking(move || {
        if resolve_env {
            let written = content.windows(SIGNING_KEY.len()).any(|part| part == SIGNING_KEY).then(|| content.clone());
            let reader = utils::file_reader(std::io::Cursor::new(content));
            let mut sources =
                shared::utils::yaml_from_reader::<_, SourcesConfigDto>(utils::EnvResolvingReader::new(reader))?;
            if let Some(written) = written {
                let reader = utils::file_reader(std::io::Cursor::new(written));
                keep_signing_secret_references(&mut sources, &shared::utils::yaml_from_reader::<_, Value>(reader)?);
            }
            Ok(sources)
        } else {
            shared::utils::yaml_from_reader::<_, SourcesConfigDto>(utils::file_reader(std::io::Cursor::new(content)))
        }
    })
    .await
    .map_err(|join_err| TuliproxError::ConfigSource(format!("Failed to read sources-config file: {join_err}")))?;
    // The parser quotes the text around an error, which can hold a resolved password here.
    parsed.map(|sources| (sources, revision)).map_err(|err| {
        TuliproxError::ConfigSource(format!(
            "Can't read the sources-config file {}: {}",
            sources_file.display(),
            yaml_error_without_content(&err)
        ))
    })
}

pub fn resolve_template_and_mapping_paths(
    paths: &ConfigPaths,
    template_path: Option<&str>,
    mapping_path: Option<&str>,
) -> (String, String) {
    let effective_template_path = utils::resolve_template_file_path(
        paths.config_path.as_str(),
        paths.template_file_path.as_deref().or(template_path),
    );
    let effective_mapping_path = utils::resolve_mapping_file_path(
        paths.config_path.as_str(),
        paths.mapping_file_path.as_deref().or(mapping_path),
    );
    (effective_template_path, effective_mapping_path)
}

pub async fn read_sources_file_from_path_with_templates(
    sources_file: &Path,
    resolve_env: bool,
    include_computed: bool,
    hdhr_config: Option<&HdHomeRunDeviceOverview>,
    prepared_templates: Option<&[shared::model::PatternTemplate]>,
) -> Result<SourcesConfigDto, TuliproxError> {
    read_sources_file_with_revision(sources_file, resolve_env, include_computed, hdhr_config, prepared_templates)
        .await
        .map(|(sources, _)| sources)
}

/// Like [`read_sources_file_from_path_with_templates`], plus the revision of the parsed bytes.
pub async fn read_sources_file_with_revision(
    sources_file: &Path,
    resolve_env: bool,
    include_computed: bool,
    hdhr_config: Option<&HdHomeRunDeviceOverview>,
    prepared_templates: Option<&[shared::model::PatternTemplate]>,
) -> Result<(SourcesConfigDto, blake3::Hash), TuliproxError> {
    let (mut sources, revision) = parse_sources_file_with_revision(sources_file, resolve_env).await?;
    if resolve_env {
        if let Err(err) = sources.prepare(include_computed, hdhr_config, prepared_templates) {
            return Err(TuliproxError::Config(format!(
                "Can't read the sources-config file: {}: {err}",
                sources_file.display()
            )));
        }
    }
    Ok((sources, revision))
}

pub async fn read_sources_file_from_path_with_options(
    sources_file: &Path,
    opts: ReadConfigOptions,
    hdhr_config: Option<&HdHomeRunDeviceOverview>,
    prepared_templates: Option<&[shared::model::PatternTemplate]>,
) -> Result<SourcesConfigDto, TuliproxError> {
    read_sources_file_from_path_with_templates(
        sources_file,
        opts.resolve_env,
        opts.include_computed,
        hdhr_config,
        prepared_templates,
    )
    .await
}

pub async fn read_sources_file_from_path(
    sources_file: &Path,
    resolve_env: bool,
    include_computed: bool,
    hdhr_config: Option<&HdHomeRunDeviceOverview>,
) -> Result<SourcesConfigDto, TuliproxError> {
    read_sources_file_from_path_with_options(
        sources_file,
        ReadConfigOptions { resolve_env, include_computed },
        hdhr_config,
        None,
    )
    .await
}

pub async fn read_sources_file_with_options(
    sources_file: &str,
    opts: ReadConfigOptions,
    hdhr_config: Option<&HdHomeRunDeviceOverview>,
    prepared_templates: Option<&[shared::model::PatternTemplate]>,
) -> Result<SourcesConfigDto, TuliproxError> {
    read_sources_file_from_path_with_options(&PathBuf::from(sources_file), opts, hdhr_config, prepared_templates).await
}

pub async fn read_sources_file(
    sources_file: &str,
    resolve_env: bool,
    include_computed: bool,
    hdhr_config: Option<&HdHomeRunDeviceOverview>,
    prepared_templates: Option<&[shared::model::PatternTemplate]>,
) -> Result<SourcesConfigDto, TuliproxError> {
    read_sources_file_with_options(
        sources_file,
        ReadConfigOptions { resolve_env, include_computed },
        hdhr_config,
        prepared_templates,
    )
    .await
}

pub fn read_config_file_with_options(config_file: &str, opts: ReadConfigOptions) -> Result<ConfigDto, TuliproxError> {
    match open_file(&std::path::PathBuf::from(config_file)) {
        Ok(file) => {
            let maybe_config: Result<ConfigDto, _> =
                shared::utils::yaml_from_reader(config_file_reader(file, opts.resolve_env));
            match maybe_config {
                Ok(mut config) => {
                    if opts.resolve_env {
                        config.prepare(opts.include_computed)?;
                    }
                    Ok(config)
                }
                Err(err) => Err(TuliproxError::Config(match renamed_config_block(config_file) {
                    Some(hint) => format!("Can't read the config file: {config_file}: {hint}"),
                    None => format!("Can't read the config file: {config_file}: {err}"),
                })),
            }
        }
        Err(err) => Err(TuliproxError::Config(format!("Can't read the config file: {config_file}: {err}"))),
    }
}

/// A config block that was renamed, explained in terms of what to change.
///
/// Unknown fields are rejected, so a configuration written for an older
/// release fails with a generic "unknown field" message. For a renamed block
/// that message names neither the new name nor what moved.
fn renamed_config_block(config_file: &str) -> Option<&'static str> {
    let file = open_file(&std::path::PathBuf::from(config_file)).ok()?;
    let raw: serde_json::Value = shared::utils::yaml_from_reader(config_file_reader(file, false)).ok()?;
    raw.get("video").and_then(|video| video.get("download")).map(|_| {
        "`video.download` is now `video.recording`: rename the block, move the keys of its nested `recording` \
         block up into it, and replace `download_priority` / `recording_priority` with `priority` (see the \
         CHANGELOG)"
    })
}

pub fn read_config_file(
    config_file: &str,
    resolve_env: bool,
    include_computed: bool,
) -> Result<ConfigDto, TuliproxError> {
    read_config_file_with_options(config_file, ReadConfigOptions { resolve_env, include_computed })
}

/// Parts of `config.yml` whose written form the API readers need: the
/// plugin settings and repository urls, the subsonic credentials and the
/// two filters. Everything else is read resolved, so a reference in a
/// typed field (a number, a boolean, an enum) resolves before it is typed.
const CONFIG_WRITTEN_PATHS: &[&[&str]] = &[
    &["plugins", "plugins", "*", "settings"],
    &["plugins", "repositories", "*", "url"],
    &["subsonic", "scrobbling", "listenbrainz", "api_url"],
    &["subsonic", "scrobbling", "lastfm", "api_key"],
    &["subsonic", "scrobbling", "lastfm", "api_secret"],
    &["subsonic", "artist_images", "theaudiodb_api_key"],
    &["subsonic", "artist_images", "fanart_api_key"],
    &["reverse_proxy", "stream_history", "filter"],
    &["web_player", "progress_filter"],
];

/// The parts of `source.yml` whose written form the API readers need: the
/// plugin configs and the redirect signing secrets.
const SOURCES_WRITTEN_PATHS: &[&[&str]] =
    &[&["inputs", "*", "plugin_config"], &["inputs", "*", "options", "redirect_signing", "secret"]];

/// The main config with references resolved, except in the sections of
/// `CONFIG_WRITTEN_PATHS`, where a reference stays as written whatever
/// type it resolves to. No preparation.
pub fn read_config_file_with_written_sections(config_file: &str) -> Result<ConfigDto, TuliproxError> {
    env_references::read_mixed_dto(config_file, "config", CONFIG_WRITTEN_PATHS)
}

/// The sources config with references resolved, except in the parts of
/// `SOURCES_WRITTEN_PATHS`, where a reference stays as written whatever
/// type it resolves to. No preparation.
pub fn read_sources_file_with_written_sections(sources_file: &Path) -> Result<SourcesConfigDto, TuliproxError> {
    let file = sources_file.to_str().ok_or_else(|| {
        TuliproxError::Config(format!("can't read sources-config file {}: path is not utf-8", sources_file.display()))
    })?;
    env_references::read_mixed_dto(file, "sources-config", SOURCES_WRITTEN_PATHS)
}

/// Merges labeled template groups, refuses duplicate names across all
/// groups and prepares the merged templates. The label names the source of
/// a group in the duplicate answer.
pub fn build_prepared_template_bundle(
    groups: &[(String, Vec<PatternTemplate>)],
) -> Result<PreparedTemplateBundle, TuliproxError> {
    struct TemplateNameUsage {
        count: usize,
        sources: HashSet<String>,
    }

    fn track_template_name(usage: &mut HashMap<String, TemplateNameUsage>, template_name: &str, source: &str) {
        let entry = usage
            .entry(template_name.to_string())
            .or_insert_with(|| TemplateNameUsage { count: 0, sources: HashSet::new() });
        entry.count = entry.count.saturating_add(1);
        entry.sources.insert(source.to_string());
    }

    let mut merged_templates: Vec<PatternTemplate> = Vec::new();
    let mut template_name_usage: HashMap<String, TemplateNameUsage> = HashMap::new();
    for (label, templates) in groups {
        for template in templates {
            track_template_name(&mut template_name_usage, template.name.as_str(), label.as_str());
        }
        merged_templates.extend(templates.iter().cloned());
    }

    let mut duplicate_templates = template_name_usage
        .iter()
        .filter_map(|(name, usage)| {
            if usage.count > 1 {
                let mut sources = usage.sources.iter().cloned().collect::<Vec<String>>();
                sources.sort();
                Some(format!("{name} [{}]", sources.join(", ")))
            } else {
                None
            }
        })
        .collect::<Vec<String>>();
    if !duplicate_templates.is_empty() {
        duplicate_templates.sort();
        return Err(TuliproxError::Config(format!(
            "Duplicate template names found across merged template sources: {}",
            duplicate_templates.join("; ")
        )));
    }

    if merged_templates.is_empty() {
        return Ok(PreparedTemplateBundle { definition: None, prepared: None, files_used: None });
    }

    let mut prepared_templates = merged_templates.clone();
    prepare_templates(&mut prepared_templates)?;

    Ok(PreparedTemplateBundle {
        definition: Some(TemplateDefinitionDto { templates: merged_templates }),
        prepared: Some(prepared_templates),
        files_used: None,
    })
}

pub fn read_templates(
    template_file_path: Option<&str>,
    resolve_env: bool,
    sources_inline_templates: Option<&[PatternTemplate]>,
    mappings_inline_templates: Option<&[PatternTemplate]>,
) -> Result<PreparedTemplateBundle, TuliproxError> {
    let mut loaded_template_files: Vec<String> = Vec::new();
    let mut groups: Vec<(String, Vec<PatternTemplate>)> = Vec::new();

    if let Some(path) = template_file_path {
        if let Some((template_paths, definition)) = read_templates_file(path, resolve_env)? {
            let file_source_label = if template_paths.is_empty() {
                format!("template file: {path}")
            } else if template_paths.len() == 1 {
                format!("template file: {}", template_paths[0].display())
            } else {
                format!(
                    "template files: {}",
                    template_paths
                        .iter()
                        .map(|template_path| template_path.display().to_string())
                        .collect::<Vec<String>>()
                        .join(", ")
                )
            };
            loaded_template_files.extend(template_paths.iter().map(|p| p.display().to_string()));
            groups.push((file_source_label, definition.templates));
        }
    }

    if let Some(templates) = sources_inline_templates {
        groups.push(("source.yml inline templates".to_string(), templates.to_vec()));
    }
    if let Some(templates) = mappings_inline_templates {
        groups.push(("mapping.yml inline templates".to_string(), templates.to_vec()));
    }

    let files_used = if loaded_template_files.is_empty() { None } else { Some(loaded_template_files) };
    let mut bundle = build_prepared_template_bundle(&groups)?;
    bundle.files_used = files_used;
    Ok(bundle)
}

/// Whether a filter or template refers to a template that is not loaded.
fn is_missing_template(err: &TuliproxError) -> bool {
    let message = err.to_string();
    message.contains("Failed to load template") || message.contains("Unknown template placeholder")
}

/// Whether the template file fails on its own: unreadable, duplicate names or a cycle. A template that is only
/// missing may be defined in the sources or the mappings, so it does not count.
fn template_file_is_broken(template_path: &str, resolve_env: bool) -> bool {
    read_templates(Some(template_path), resolve_env, None, None).is_err_and(|err| !is_missing_template(&err))
}

/// The warning for a tolerated mapping failure. The error itself never enters the text: it can
/// quote resolved file content, including env values.
fn mapping_failure_warning(mapping_path: &str, stage: &str) -> String {
    format!("Failed to {stage} mapping file {mapping_path}; continuing without mappings")
}

pub async fn read_app_config_dto(
    paths: &ConfigPaths,
    resolve_env: bool,
    include_computed: bool,
) -> Result<AppConfigDto, TuliproxError> {
    read_app_config_dto_inner(paths, resolve_env, include_computed, false).await
}

/// Like [`read_app_config_dto`], but a mapping or template file that cannot be read or prepared only
/// logs a warning and answers without its content. The config endpoint uses this so a hand-broken
/// file does not lock the Web UI; its page stays reachable to repair it.
pub async fn read_app_config_dto_tolerant(
    paths: &ConfigPaths,
    resolve_env: bool,
    include_computed: bool,
) -> Result<AppConfigDto, TuliproxError> {
    read_app_config_dto_inner(paths, resolve_env, include_computed, true).await
}

#[allow(clippy::too_many_lines)]
async fn read_app_config_dto_inner(
    paths: &ConfigPaths,
    resolve_env: bool,
    include_computed: bool,
    tolerant: bool,
) -> Result<AppConfigDto, TuliproxError> {
    let config_file = paths.config_file_path.as_str();
    let sources_file = paths.sources_file_path.as_str();
    let api_proxy_file = paths.api_proxy_file_path.as_str();

    let config = read_config_file(config_file, resolve_env, include_computed)?;

    // Resolve effective paths for templates and mappings (with robust fallbacks)
    let (effective_template_path, effective_mapping_path) =
        resolve_template_and_mapping_paths(paths, config.template_path.as_deref(), config.mapping_path.as_deref());

    let mut sources = parse_sources_file_from_path(&PathBuf::from(sources_file), resolve_env).await?;
    let mut mapping_warning_logged = false;
    let mut warn_mapping_failure = |stage: &str| {
        if !mapping_warning_logged {
            warn!("{}", mapping_failure_warning(&effective_mapping_path, stage));
            mapping_warning_logged = true;
        }
    };
    let mut templates_incomplete = false;
    let mut mappings = match read_mappings_file_unprepared(&effective_mapping_path, resolve_env) {
        Ok(mapping) => mapping.map(|(_, mapping)| mapping),
        Err(_) if tolerant => {
            warn_mapping_failure("read");
            templates_incomplete = true;
            None
        }
        Err(err) => return Err(err),
    };

    let template_bundle = match read_templates(
        Some(&effective_template_path),
        resolve_env,
        sources.templates.as_deref(),
        mappings.as_ref().and_then(|mapping| mapping.mappings.templates.as_deref()),
    ) {
        Ok(bundle) => bundle,
        Err(_) if tolerant && template_file_is_broken(&effective_template_path, resolve_env) => {
            // The parser quotes the text around an error, which can hold env values.
            warn!("Failed to load template file {effective_template_path}; continuing without templates");
            templates_incomplete = true;
            PreparedTemplateBundle { definition: None, prepared: None, files_used: None }
        }
        Err(err) if tolerant && mappings.is_some() => {
            // The mapping templates may be the reason (duplicate or broken); retry without them.
            match read_templates(Some(&effective_template_path), resolve_env, sources.templates.as_deref(), None) {
                Ok(bundle) => {
                    warn_mapping_failure("prepare");
                    templates_incomplete = true;
                    mappings = None;
                    bundle
                }
                Err(_) => return Err(err),
            }
        }
        Err(err) if tolerant && templates_incomplete && is_missing_template(&err) => {
            // A template of the broken mapping file is missing; continue without the bundle.
            PreparedTemplateBundle { definition: None, prepared: None, files_used: None }
        }
        Err(err) => return Err(err),
    };
    let templates = template_bundle.definition;
    let prepared_templates = template_bundle.prepared;

    if resolve_env {
        let sources_before_prepare = (tolerant && templates_incomplete).then(|| sources.clone());
        match sources.prepare(
            include_computed,
            config.get_hdhr_device_overview().as_ref(),
            prepared_templates.as_deref(),
        ) {
            Ok(()) => {}
            Err(err) if tolerant && templates_incomplete && is_missing_template(&err) => {
                // Only a template of the broken file is missing: hand back the
                // sources unprepared instead of failing the whole read.
                if let Some(unprepared) = sources_before_prepare {
                    sources = unprepared;
                }
            }
            Err(err) => return Err(err),
        }
        let mut mapping_prepare_failed = false;
        if let Some(mapping) = mappings.as_mut() {
            match mapping.mappings.prepare(prepared_templates.as_deref()) {
                Ok(()) => {}
                Err(_) if tolerant => {
                    warn_mapping_failure("prepare");
                    mapping_prepare_failed = true;
                }
                Err(err) => return Err(err),
            }
        }
        if mapping_prepare_failed {
            mappings = None;
        }
    }

    // Keep templates centralized in AppConfigDto.templates.
    sources.templates = None;
    if let Some(mapping) = mappings.as_mut() {
        mapping.mappings.templates = None;
    }

    // Administrative read of the whole config: keep a pre-existing
    // duplicate music password loadable so it can be repaired.
    let api_proxy = match read_api_proxy_file_with_templates_allowing_duplicate_subsonic_passwords(
        api_proxy_file,
        resolve_env,
        prepared_templates.as_deref(),
    ) {
        Ok(api_proxy) => api_proxy,
        Err(err) => {
            // Surface the fault instead of silently returning a config without api_proxy
            log::warn!("Failed to read api-proxy config '{api_proxy_file}': {err}");
            None
        }
    };

    let subsonic_enabled = config.subsonic.as_ref().is_some_and(|subsonic| subsonic.enabled);
    Ok(AppConfigDto {
        config,
        sources,
        mappings,
        templates,
        api_proxy,
        subsonic_enabled,
        music_enabled: false,
        library_directories: Vec::new(),
    })
}

fn apply_prepared_mappings(
    app_config: &mut AppConfig,
    paths: &mut ConfigPaths,
    mappings_file: &str,
    mapping_paths: Option<&Vec<PathBuf>>,
    mapping: &mut shared::model::MappingsDto,
    prepared_templates: Option<&[PatternTemplate]>,
) {
    match mapping.mappings.prepare(prepared_templates) {
        Ok(()) => match tuliprox_core::model::CompiledMappings::try_from(&*mapping) {
            Ok(mappings) => {
                app_config.set_mappings(mappings_file, &mappings);
                paths.mapping_files_used =
                    mapping_paths.map(|items| items.iter().map(|p| p.display().to_string()).collect::<Vec<String>>());
            }
            Err(err) => {
                error!("Failed to compile mapping '{mappings_file}': {err}. Skipping mapping registration.");
                paths.mapping_files_used = None;
            }
        },
        Err(err) => {
            error!("Failed to prepare mapping '{mappings_file}': {err}. Skipping mapping registration.");
            paths.mapping_files_used = None;
        }
    }
}

pub async fn capture_batch_revisions(sources: &SourcesConfigDto) -> Vec<(PathBuf, blake3::Hash)> {
    let mut revisions = Vec::new();
    for input in &sources.inputs {
        if input.input_type.is_batch() {
            if let Ok(path) = tuliprox_repository::get_csv_file_path(&input.url) {
                if let Ok(content) = fs::read(&path).await {
                    revisions.push((path, blake3::hash(&content)));
                }
            }
        }
    }
    revisions
}

pub async fn prepare_sources_batch(
    sources: &mut SourcesConfigDto,
    include_computed: bool,
) -> Result<(), TuliproxError> {
    let mut current_index = 0;
    let max_id_in_source = sources
        .inputs
        .iter()
        .flat_map(|item| {
            std::iter::once(item.id).chain(item.aliases.as_ref().into_iter().flatten().map(|alias| alias.id))
        })
        .max()
        .unwrap_or(0);

    current_index = std::cmp::max(current_index, max_id_in_source);

    for input in &mut sources.inputs {
        // Normalize batch type from URL before deciding whether aliases must be loaded from CSV.
        input.prepare_type()?;
        match get_batch_aliases(input.input_type, input.url.as_str()).await {
            Ok(Some((_, aliases))) => {
                if let Some(idx) = input.prepare_batch(aliases, current_index)? {
                    current_index = idx;
                }
            }
            Ok(None) => {}
            Err(err) => {
                error!("Failed to read config files aliases: {err}");
                return Err(err);
            }
        }
    }
    // The address of an `auto` source depends on the first account, and any input can link it. So all aliases come
    // first, then the addresses, then the links.
    if include_computed {
        sources.resolve_auto_epg_sources()?;
    }
    for input in &mut sources.inputs {
        input.prepare_epg(include_computed, sources.epg_sources.as_deref().unwrap_or_default())?;
    }
    Ok(())
}

pub async fn get_batch_aliases(
    input_type: InputType,
    url: &str,
) -> Result<Option<(PathBuf, Vec<ConfigInputAliasDto>)>, TuliproxError> {
    // An inline batch has no CSV; its aliases are in the source file.
    if matches!(input_type, InputType::M3uBatch | InputType::XtreamBatch | InputType::StalkerBatch)
        && !url.trim().is_empty()
    {
        if url.starts_with(PROVIDER_SCHEME_PREFIX) {
            return Err(TuliproxError::Config(format!(
                "Batch input type '{input_type}' does not support provider:// URLs. \
Use a batch:// URL or a local CSV path (absolute/relative)."
            )));
        }

        return match csv_read_inputs(input_type, url).await {
            Ok((file_path, batch_aliases)) => Ok(Some((file_path, batch_aliases))),
            Err(err) => Err(TuliproxError::Config(format!("{err}"))),
        };
    }
    Ok(None)
}

pub async fn prepare_users(app_config_dto: &mut AppConfigDto, app_config: &AppConfig) -> Result<(), TuliproxError> {
    let use_user_db = app_config_dto.api_proxy.as_ref().is_some_and(|p| p.use_user_db);

    if use_user_db {
        let user_db_path = get_api_user_db_path(app_config);
        if file_exists_async(&user_db_path).await {
            match load_api_user(app_config).await {
                Ok(stored_users) => {
                    if let Some(api_proxy) = app_config_dto.api_proxy.as_mut() {
                        api_proxy.user.extend(stored_users.iter().map(TargetUserDto::from));
                    }
                }
                Err(err) => {
                    return Err(TuliproxError::ConfigApiProxy(format!(
                        "Failed to load users from DB at {}: {err}",
                        user_db_path.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Where the failover override files live: the CLI path wins over `failover_path` of `config.yml`,
/// a relative path is resolved against the config directory.
pub fn resolve_failover_source(paths: &ConfigPaths, config: &Config, resolve_env: bool) -> FailoverSource {
    let configured = paths.failover_file_path.as_deref().or(config.failover_path.as_deref()).map(|path| {
        if resolve_env {
            resolve_env_var(path)
        } else {
            path.to_string()
        }
    });
    resolve_failover_path(&paths.config_path, configured.as_deref())
}

/// Loads the failover override files. A load error does not stop the start: the snapshot stays empty,
/// carries the error and refuses write-back, while playback and automatic grouping keep working.
fn read_failover_overrides(paths: &ConfigPaths, config: &Config, resolve_env: bool) -> FailoverOverrides {
    let source = resolve_failover_source(paths, config, resolve_env);
    match load_failover_overrides(&source) {
        Ok(overrides) => {
            if !overrides.sections.is_empty() {
                info!(
                    "Failover overrides: {} target section(s) from {} file(s)",
                    overrides.sections.len(),
                    overrides.files_used.len()
                );
            }
            overrides
        }
        Err(err) => {
            error!("Failed to load failover overrides, failover group overrides are disabled: {err}");
            FailoverOverrides { source: Some(source), error: Some(err.to_string()), ..FailoverOverrides::default() }
        }
    }
}

#[allow(clippy::too_many_lines)]
pub async fn read_initial_app_config(
    paths: &mut ConfigPaths,
    resolve_env: bool,
    include_computed: bool,
    server_mode: bool,
) -> Result<AppConfig, TuliproxError> {
    let config_path = paths.config_path.as_str();
    let config_file = paths.config_file_path.as_str();
    let sources_file = paths.sources_file_path.as_str();

    let config_dto = read_config_file(config_file, resolve_env, include_computed)?;

    let configured_mapping_path = paths
        .mapping_file_path
        .as_deref()
        .or(config_dto.mapping_path.as_deref())
        .map(|path| if resolve_env { resolve_env_var(path) } else { path.to_string() });
    let configured_template_path = paths
        .template_file_path
        .as_deref()
        .or(config_dto.template_path.as_deref())
        .map(|path| if resolve_env { resolve_env_var(path) } else { path.to_string() });

    paths.mapping_file_path = Some(utils::resolve_mapping_file_path(config_path, configured_mapping_path.as_deref()));
    paths.template_file_path =
        Some(utils::resolve_template_file_path(config_path, configured_template_path.as_deref()));

    let (mut sources_dto, source_revision) =
        parse_sources_file_with_revision(&PathBuf::from(sources_file), resolve_env).await?;
    let mut loaded_revisions = capture_batch_revisions(&sources_dto).await;
    loaded_revisions.push((PathBuf::from(sources_file), source_revision));

    let (mapping_paths, mut mappings_dto) = if let Some(mappings_file) = &paths.mapping_file_path {
        match read_mappings_file_unprepared(mappings_file.as_str(), resolve_env) {
            Ok(Some((mapping_paths, mappings))) => (Some(mapping_paths), Some(mappings)),
            Ok(None) => (None, None),
            Err(err) => return Err(err),
        }
    } else {
        (None, None)
    };

    let template_bundle = read_templates(
        paths.template_file_path.as_deref(),
        resolve_env,
        sources_dto.templates.as_deref(),
        mappings_dto.as_ref().and_then(|mapping| mapping.mappings.templates.as_deref()),
    )?;
    let prepared_templates = template_bundle.prepared;
    let template_files_used = template_bundle.files_used;

    prepare_sources_batch(&mut sources_dto, include_computed).await?;

    if resolve_env {
        sources_dto.prepare(
            include_computed,
            config_dto.get_hdhr_device_overview().as_ref(),
            prepared_templates.as_deref(),
        )?;
    }
    sources_dto.templates = None;
    let mut sources: SourcesConfig = SourcesConfig::try_from(sources_dto)?;
    // The live sources carry the merged templates, so the filters of preview,
    // radio and TV also know the ones from template.yml and the mapping files.
    sources.templates.clone_from(&prepared_templates);
    let mut config: Config = Config::from(config_dto);
    if resolve_env {
        // The main config was prepared before the templates were read, a broken filter refuses the load here.
        let filters = config.compile_filters(prepared_templates.as_deref())?;
        config.set_filters(filters);
    }
    config.prepare(config_path, paths.home_path.as_str())?;
    paths.storage_path.clone_from(&config.storage_dir);
    config.update_runtime();
    let failover = read_failover_overrides(paths, &config, resolve_env);

    let mut app_config = AppConfig {
        config: Arc::new(ArcSwap::from_pointee(config)),
        sources: Arc::new(ArcSwap::from_pointee(sources)),
        hdhomerun: Arc::new(ArcSwapAny::default()),
        plugins: Arc::default(),
        api_proxy: Arc::new(ArcSwapAny::default()),
        paths: Arc::new(ArcSwap::from_pointee(paths.clone())),
        file_locks: Arc::new(FileLockManager::default()),
        custom_stream_response: Arc::new(ArcSwapAny::default()),
        access_token_secret: generate_default_access_secret()?,
        encrypt_secret: generate_default_encrypt_secret()?,
        media_tools: Arc::new(MediaToolCapabilities::new()),
        failover: Arc::new(ArcSwap::from_pointee(failover)),
    };
    app_config.prepare(include_computed)?;
    for (path, revision) in loaded_revisions {
        app_config.file_locks.record_loaded_revision(&path, revision).await;
    }
    //print_info(&app_config);

    if let Some(mappings_file) = paths.mapping_file_path.clone() {
        if let Some(mapping) = mappings_dto.as_mut() {
            apply_prepared_mappings(
                &mut app_config,
                paths,
                mappings_file.as_str(),
                mapping_paths.as_ref(),
                mapping,
                prepared_templates.as_deref(),
            );
        } else {
            info!("Mapping file: not used");
        }
    }

    let current_paths = app_config.paths.load_full();
    let mut merged_paths = current_paths.as_ref().clone();
    merged_paths.mapping_files_used = paths.mapping_files_used.clone();
    merged_paths.template_files_used = template_files_used;
    app_config.paths.store(Arc::new(merged_paths));

    if server_mode {
        match read_api_proxy_config_at_startup(&app_config, resolve_env).await {
            Ok(Some(api_proxy)) => app_config.set_api_proxy_at_startup(api_proxy)?,
            Ok(None) => info!("Api-Proxy file: not used"),
            Err(err) => exit!("{err}"),
        }
    }

    Ok(app_config)
}

pub async fn read_user_filter_templates(config: &AppConfig) -> Result<Option<Vec<PatternTemplate>>, TuliproxError> {
    let paths = config.paths.load();
    let cfg = config.config.load();
    load_prepared_global_templates(&paths, &cfg).await
}

pub async fn load_prepared_global_templates(
    paths: &ConfigPaths,
    config: &Config,
) -> Result<Option<Vec<PatternTemplate>>, TuliproxError> {
    let sources_inline_templates =
        parse_sources_file_from_path(Path::new(&paths.sources_file_path), true).await?.templates;

    // Use robust fallbacks for mapping and template paths
    let (effective_template_path, effective_mapping_path) =
        resolve_template_and_mapping_paths(paths, config.template_path.as_deref(), config.mapping_path.as_deref());

    let mapping_inline_templates = read_mappings_file_unprepared(effective_mapping_path.as_ref(), true)?
        .map(|(_, mapping)| mapping)
        .and_then(|mapping| mapping.mappings.templates);

    let template_bundle = read_templates(
        Some(effective_template_path.as_ref()),
        true,
        sources_inline_templates.as_deref(),
        mapping_inline_templates.as_deref(),
    )?;
    Ok(template_bundle.prepared)
}

pub fn read_api_proxy_file(
    api_proxy_file: &str,
    resolve_env: bool,
) -> Result<Option<ApiProxyConfigDto>, TuliproxError> {
    read_api_proxy_file_with_templates(api_proxy_file, resolve_env, None)
}

pub fn read_api_proxy_file_with_templates(
    api_proxy_file: &str,
    resolve_env: bool,
    templates: Option<&[PatternTemplate]>,
) -> Result<Option<ApiProxyConfigDto>, TuliproxError> {
    read_api_proxy_file_inner(api_proxy_file, resolve_env, templates, false)
}

/// Administrative read: a pre-existing duplicate music password must
/// not keep the users from loading, so an admin can repair it in the
/// UI. Saves stay strict.
pub fn read_api_proxy_file_with_templates_allowing_duplicate_subsonic_passwords(
    api_proxy_file: &str,
    resolve_env: bool,
    templates: Option<&[PatternTemplate]>,
) -> Result<Option<ApiProxyConfigDto>, TuliproxError> {
    read_api_proxy_file_inner(api_proxy_file, resolve_env, templates, true)
}

fn read_api_proxy_file_inner(
    api_proxy_file: &str,
    resolve_env: bool,
    templates: Option<&[PatternTemplate]>,
    allow_duplicate_subsonic_passwords: bool,
) -> Result<Option<ApiProxyConfigDto>, TuliproxError> {
    open_file(&std::path::PathBuf::from(api_proxy_file)).map_or(Ok(None), |file| {
        let maybe_api_proxy: Result<ApiProxyConfigDto, _> =
            shared::utils::yaml_from_reader(config_file_reader(file, resolve_env));
        match maybe_api_proxy {
            Ok(mut api_proxy_dto) => {
                if resolve_env {
                    // A recoverable error keeps the last good config alive during hot reload
                    let prepared = if allow_duplicate_subsonic_passwords {
                        api_proxy_dto.prepare_with_templates_allowing_duplicate_subsonic_passwords(templates)
                    } else {
                        api_proxy_dto.prepare_with_templates(templates)
                    };
                    if let Err(err) = prepared {
                        return Err(TuliproxError::Config(format!("can't read api-proxy-config file: {err}")));
                    }
                }
                Ok(Some(api_proxy_dto))
            }
            Err(err) => Err(TuliproxError::Config(format!(
                "can't read api-proxy-config file {api_proxy_file}: {}",
                yaml_error_without_content(&err)
            ))),
        }
    })
}

pub async fn read_api_proxy(config: &AppConfig, resolve_env: bool) -> Result<Option<ApiProxyConfig>, TuliproxError> {
    read_api_proxy_config(config, resolve_env).await
}

async fn write_config_file<T>(
    file_path: &str,
    backup_dir: &str,
    config: &T,
    default_name: &str,
) -> Result<(), TuliproxError>
where
    T: ?Sized + Serialize,
{
    write_config_text_file(file_path, backup_dir, &config_to_yaml(config)?, default_name, None).await?;
    Ok(())
}

fn config_to_yaml<T: ?Sized + Serialize>(config: &T) -> Result<String, TuliproxError> {
    let mut serialized = String::new();
    let options = serde_saphyr::ser_options! {prefer_block_scalars: false};
    serde_saphyr::to_fmt_writer_with_options(&mut serialized, &config, options)
        .map_err(|err| TuliproxError::Config(format!("Could not serialize config: {err}")))?;
    Ok(serialized)
}

/// Creates a timestamped backup of `file_path` in `backup_dir` and prunes old snapshots.
pub async fn backup_config_text_file(file_path: &Path, backup_dir: &str) -> Result<(), TuliproxError> {
    fs::create_dir_all(backup_dir)
        .await
        .map_err(|err| TuliproxError::Config(format!("Could not create backup directory {backup_dir}: {err}")))?;
    tuliprox_core::utils::backup_config_file(file_path, Path::new(backup_dir))
        .await
        .map_err(|err| TuliproxError::Config(format!("Could not back up {}: {err}", file_path.display())))?;
    if let Err(err) = tuliprox_core::utils::prune_config_backups(file_path, Path::new(backup_dir)).await {
        warn!("Could not prune configuration backups: {err}");
    }
    Ok(())
}

/// Atomically writes raw text content to a config file without creating a backup.
pub async fn write_config_text_file_without_backup(
    file_path: &str,
    content: &str,
    default_name: &str,
) -> Result<bool, TuliproxError> {
    let path = PathBuf::from(file_path);
    let parent_dir = path.parent().ok_or_else(|| {
        TuliproxError::Config(format!(
            "Could not write file {}: missing parent directory",
            path.to_str().unwrap_or("?")
        ))
    })?;

    let dest_file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or(default_name);

    let mut tmp_path = parent_dir.to_path_buf();
    tmp_path.push(format!(
        ".{dest_file_name}.tmp-{}-{}",
        std::process::id(),
        Local::now().timestamp_nanos_opt().unwrap_or_default()
    ));

    replace_with_temp_file(&path, &tmp_path, content).await
}

pub(crate) async fn file_is_writable(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path).await else { return false };
    if metadata.permissions().readonly() {
        return false;
    }
    fs::OpenOptions::new().write(true).open(path).await.is_ok()
}

/// Atomically writes raw text content to a config file with backup.
///
/// Returns `Ok(true)` when the file was written, `Ok(false)` when the content was
/// already identical to the existing file (no-op).
///
/// When `expected_revision` is provided, the destination file is re-read and its
/// blake3 hash is compared before writing. A mismatch produces a conflict error
/// and the file is left untouched.
pub async fn write_config_text_file(
    file_path: &str,
    backup_dir: &str,
    content: &str,
    default_name: &str,
    expected_revision: Option<blake3::Hash>,
) -> Result<bool, TuliproxError> {
    let path = PathBuf::from(file_path);

    let revision_content = if let Some(expected) = expected_revision {
        let current = fs::read(&path).await.map_err(|err| {
            TuliproxError::Config(format!(
                "Could not re-read {} before applying an internal patch: {err}",
                path.to_str().unwrap_or("?")
            ))
        })?;
        if blake3::hash(&current) != expected {
            return Err(TuliproxError::Config(
                "source.yml changed while an internal patch was being prepared; retrying later".to_string(),
            ));
        }
        Some(current)
    } else {
        None
    };

    let destination_exists = if let Some(current) = revision_content.as_deref() {
        if current == content.as_bytes() {
            return Ok(false);
        }
        true
    } else {
        let exists = file_exists_async(&path).await;
        if exists && fs::read_to_string(&path).await.is_ok_and(|existing| existing == content) {
            return Ok(false);
        }
        exists
    };

    if destination_exists {
        backup_config_text_file(&path, backup_dir).await?;
        info!("Saving file to {}", path.to_str().unwrap_or("?"));
    }

    write_config_text_file_without_backup(file_path, content, default_name).await
}

/// Writes `content` to a fresh temp file. On unix the temp file
/// gets the permission bits of the file it replaces, or owner-only
/// (0600) for a new file, before any content lands in it, so the
/// rename never widens access to a file that holds credentials.
async fn write_temp_file_keeping_mode(path: &Path, tmp_path: &Path, content: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        use tokio::io::AsyncWriteExt as _;
        let mode = fs::metadata(path).await.map_or(0o600, |meta| meta.permissions().mode() & 0o777);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true).mode(0o600);
        let mut file = fs::OpenOptions::from(options).open(tmp_path).await?;
        fs::set_permissions(tmp_path, std::fs::Permissions::from_mode(mode)).await?;
        file.write_all(content.as_bytes()).await?;
        file.flush().await?;
        return Ok(());
    }
    #[allow(unreachable_code)]
    {
        let _ = path;
        fs::write(tmp_path, content).await
    }
}

/// Writes `content` to `tmp_path` and atomically moves it over `path`.
async fn replace_with_temp_file(path: &Path, tmp_path: &Path, content: &str) -> Result<bool, TuliproxError> {
    if let Err(err) = write_temp_file_keeping_mode(path, tmp_path, content).await {
        let _ = fs::remove_file(tmp_path).await;
        return Err(TuliproxError::Config(format!(
            "Could not write temp file {}: {err}",
            tmp_path.to_str().unwrap_or("?")
        )));
    }

    match fs::rename(tmp_path, path).await {
        Ok(()) => Ok(true),
        Err(err) => {
            // Windows doesn't allow overwriting an existing file via rename.
            #[cfg(windows)]
            {
                if replace_file_windows(tmp_path, path).is_ok() {
                    return Ok(true);
                }
            }

            // Best-effort cleanup; if the temp file can't be removed, ignore it.
            let _ = fs::remove_file(tmp_path).await;
            Err(TuliproxError::Config(format!(
                "Could not replace file {} with {}: {err}",
                path.to_str().unwrap_or("?"),
                tmp_path.to_str().unwrap_or("?")
            )))
        }
    }
}

#[cfg(windows)]
fn replace_file_windows(source: &Path, target: &Path) -> std::io::Result<()> {
    use std::{io, os::windows::ffi::OsStrExt};
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH};

    let mut source_wide: Vec<u16> = source.as_os_str().encode_wide().collect();
    source_wide.push(0);
    let mut target_wide: Vec<u16> = target.as_os_str().encode_wide().collect();
    target_wide.push(0);

    // SAFETY: both paths are NUL-terminated UTF-16 buffers that remain alive for
    // the call. `MOVEFILE_REPLACE_EXISTING` leaves the target in place on error.
    let ok = unsafe {
        MoveFileExW(source_wide.as_ptr(), target_wide.as_ptr(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub async fn save_api_proxy(
    file_path: &str,
    backup_dir: &str,
    config: &ApiProxyConfigDto,
) -> Result<(), TuliproxError> {
    move_legacy_plans(file_path, backup_dir).await?;
    write_config_file(file_path, backup_dir, config, "api-proxy.yml").await
}

/// Saves the wanted config while keeping the `${env:VAR}` references of
/// unchanged values as written in the file. A missing file is written as
/// wanted; a file that exists but cannot be read or parsed is an error
/// and stays untouched. While the user db owns the accounts, the
/// accounts in the file stay as they are.
pub async fn save_api_proxy_preserving_env(
    file_path: &str,
    backup_dir: &str,
    wanted: &ApiProxyConfigDto,
) -> Result<(), TuliproxError> {
    let wanted = wanted.clone();
    let plain = to_json(&wanted)?.to_string();
    if plain.contains(ENV_SCALAR_TOKEN) || plain.contains(ENV_SCALAR_MARK) {
        return Err(TuliproxError::Config("api-proxy config holds a reserved text".to_string()));
    }
    let read_path = file_path.to_string();
    // Reading and parsing the file run on the blocking pool. The caller
    // holds the file lock across this call.
    let text = tokio::task::spawn_blocking(move || {
        let mut wanted = wanted;
        let mut config = if let Some((raw, resolved)) = read_api_proxy_raw_and_resolved(&read_path)? {
            if wanted.use_user_db {
                wanted.user.clone_from(&resolved.user);
            }
            config_for_write(&raw, &resolved, &wanted)?
        } else {
            if wanted.use_user_db {
                wanted.user.clear();
            }
            to_json(&wanted)?
        };
        mark_remaining_user_refs(&mut config);
        // A reference whose style fits no YAML form only fails the save when it
        // stays in the written config. Changed or deleted fields never reach it.
        if has_unmarkable_env_scalar(&config) {
            return Err(TuliproxError::Config(
                "a value with an environment variable in api-proxy.yml can't be written back unchanged, \
                 use a variable without both kinds of quotes"
                    .to_string(),
            ));
        }
        let mut scalars = Vec::new();
        take_env_scalars(&mut config, &mut scalars);
        let text = config_to_yaml(&config)?;
        let text = replace_env_scalars(&text, &scalars);
        let resolved_text = resolve_env_var(&text);
        let parsed: ApiProxyConfigDto = shared::utils::yaml_from_reader(resolved_text.as_bytes()).map_err(|err| {
            TuliproxError::Config(format!(
                "could not verify api-proxy.yml before writing: {}",
                yaml_error_without_content(&err)
            ))
        })?;
        let mut expected_json = to_json(&wanted)?;
        env_references::resolve_refs_in_value(&mut expected_json);
        let expected: ApiProxyConfigDto = serde_json::from_value(expected_json).map_err(|_| {
            TuliproxError::Config("the wanted api-proxy config could not be resolved for comparison".to_string())
        })?;
        if prepared_json(&parsed)? != prepared_json(&expected)? {
            return Err(TuliproxError::Config(
                "the config written to api-proxy.yml does not match the wanted config; the file was not changed"
                    .to_string(),
            ));
        }
        Ok(text)
    })
    .await
    .map_err(|err| TuliproxError::Config(format!("could not save api-proxy config: {err}")))??;
    move_legacy_plans(file_path, backup_dir).await?;
    write_config_text_file(file_path, backup_dir, &text, "api-proxy.yml", None).await?;
    Ok(())
}

/// Reads the api-proxy file once, as written and with references resolved.
fn read_api_proxy_raw_and_resolved(api_proxy_file: &str) -> Result<Option<(Value, ApiProxyConfigDto)>, TuliproxError> {
    env_references::read_raw_and_resolved(api_proxy_file, "api-proxy-config", false)
}

fn to_json(config: &ApiProxyConfigDto) -> Result<Value, TuliproxError> {
    serde_json::to_value(config).map_err(|err| TuliproxError::Config(format!("Could not serialize config: {err}")))
}

/// The prepared form used for comparisons: defaults and normalization
/// applied. A DTO that fails validation still compares by these values.
fn prepared_json(dto: &ApiProxyConfigDto) -> Result<Value, TuliproxError> {
    let mut prepared = dto.clone();
    let _ = prepared.prepare();
    to_json(&prepared)
}

fn json_items<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn json_items_mut<'a>(value: &'a mut Value, key: &str) -> &'a mut [Value] {
    value.get_mut(key).and_then(Value::as_array_mut).map_or(&mut [], Vec::as_mut_slice)
}

fn json_name<'a>(value: &'a Value, key: &str) -> &'a str { value.get(key).and_then(Value::as_str).unwrap_or_default() }

/// Pairs each resolved entry with the raw entry of the same list: by the
/// identity `key` when the raw entry carries it as plain text, else by
/// position. Preparation can sort a list, so position alone pairs the
/// wrong raw entry with a resolved one whenever the file order differs.
fn pair_entries<'a>(raw_items: &'a [Value], resolved_items: &'a [Value], key: &str) -> Vec<(&'a Value, &'a Value)> {
    let mut used = vec![false; raw_items.len()];
    let mut pairs = Vec::new();
    for (index, resolved) in resolved_items.iter().enumerate() {
        let identity = json_name(resolved, key);
        let found = raw_items.iter().enumerate().find(|(raw_index, item)| {
            !used[*raw_index] && {
                let raw_name = json_name(item, key);
                !raw_name.is_empty() && raw_name == identity && !raw_name.contains("${env:")
            }
        });
        let candidate = found
            .map(|(raw_index, _)| raw_index)
            .or_else(|| raw_items.get(index).map(|_| index).filter(|raw_index| !used[*raw_index]))
            .or_else(|| used.iter().position(|taken| !taken));
        if let Some(raw_index) = candidate {
            used[raw_index] = true;
            pairs.push((&raw_items[raw_index], resolved));
        }
    }
    pairs
}

/// Builds the config to write: the wanted config with the env references
/// of the file. `raw` is the file as written, `resolved` the same file with
/// the references resolved. Servers and accounts pair up by name, which is
/// unique in the whole file. A target can be listed more than once.
fn config_for_write(
    raw: &Value,
    resolved: &ApiProxyConfigDto,
    wanted: &ApiProxyConfigDto,
) -> Result<Value, TuliproxError> {
    let mut result = to_json(wanted)?;
    let resolved = prepared_json(resolved)?;
    let wanted = prepared_json(wanted)?;
    keep_env_references(&mut result, raw, &resolved, &wanted, &["server", "user", "plans"]);

    let servers: HashMap<&str, (&Value, &Value)> =
        pair_entries(json_items(raw, "server"), json_items(&resolved, "server"), "name")
            .into_iter()
            .map(|(raw, server)| (json_name(server, "name"), (raw, server)))
            .collect();
    for (target, wanted) in json_items_mut(&mut result, "server").iter_mut().zip(json_items(&wanted, "server")) {
        if let Some((raw, resolved)) = servers.get(json_name(wanted, "name")) {
            keep_env_references(target, raw, resolved, wanted, &[]);
        }
    }

    let blocks: Vec<(&Value, &Value)> = pair_entries(json_items(raw, "user"), json_items(&resolved, "user"), "target");
    let accounts: HashMap<&str, (&Value, &Value)> = blocks
        .iter()
        .flat_map(|(raw, block)| {
            pair_entries(json_items(raw, "credentials"), json_items(block, "credentials"), "username")
        })
        .map(|(raw, account)| (json_name(account, "username"), (raw, account)))
        .collect();
    for (index, (target, wanted)) in
        json_items_mut(&mut result, "user").iter_mut().zip(json_items(&wanted, "user")).enumerate()
    {
        let same_name = |(_, block): &&(&Value, &Value)| block.get("target") == wanted.get("target");
        if let Some((raw, resolved)) = blocks.get(index).filter(same_name).or_else(|| blocks.iter().find(same_name)) {
            keep_env_references(target, raw, resolved, wanted, &["credentials"]);
        }
        for (target, wanted) in json_items_mut(target, "credentials").iter_mut().zip(json_items(wanted, "credentials"))
        {
            if let Some((raw, resolved)) = accounts.get(json_name(wanted, "username")) {
                keep_env_references(target, raw, resolved, wanted, &[]);
            }
        }
    }
    Ok(result)
}

/// `ApiProxyConfigDto` has no plans, so writing it would drop plans that are
/// still in api-proxy.yml. They go to plans.yml first.
async fn move_legacy_plans(api_proxy_file: &str, backup_dir: &str) -> Result<(), TuliproxError> {
    let plans_path = plans_file_path(api_proxy_file);
    if plans_path.exists() {
        return Ok(());
    }
    let Some(plans) = read_legacy_api_proxy_plans(api_proxy_file, true) else {
        return Ok(());
    };
    let mut plans = PlansConfigDto { plans };
    plans
        .prepare()
        .map_err(|err| TuliproxError::ConfigApiProxy(format!("Plans in {api_proxy_file} are invalid: {err}")))?;
    save_plans(&plans_path.to_string_lossy(), backup_dir, &plans).await
}

/// Path of the standalone plans file, sibling to api-proxy.yml.
pub fn plans_file_path(api_proxy_file_path: &str) -> PathBuf {
    let parent = Path::new(api_proxy_file_path).parent();
    let candidates = ["plans.yml", "plans.yaml", "plan.yml", "plan.yaml"];
    if let Some(dir) = parent {
        for candidate in candidates {
            let p = dir.join(candidate);
            if p.exists() {
                return p;
            }
        }
        dir.join("plans.yml")
    } else {
        for candidate in candidates {
            let p = PathBuf::from(candidate);
            if p.exists() {
                return p;
            }
        }
        PathBuf::from("plans.yml")
    }
}

pub fn read_plans_file(plans_file: &str, resolve_env: bool) -> Result<Option<PlansConfigDto>, TuliproxError> {
    open_file(&PathBuf::from(plans_file)).map_or(Ok(None), |file| {
        let parsed: Result<PlansConfigDto, _> = shared::utils::yaml_from_reader(config_file_reader(file, resolve_env));
        match parsed {
            Ok(mut dto) => {
                if resolve_env {
                    if let Err(err) = dto.prepare() {
                        return Err(TuliproxError::Config(format!("can't read plans file: {err}")));
                    }
                }
                Ok(Some(dto))
            }
            Err(err) => Err(TuliproxError::Config(format!("can't read plans file: {err}"))),
        }
    })
}

pub async fn save_plans(file_path: &str, backup_dir: &str, config: &PlansConfigDto) -> Result<(), TuliproxError> {
    env_references::save_preserving_env(
        file_path,
        backup_dir,
        config,
        "plans.yml",
        "plans",
        Arc::new(|dto: &mut PlansConfigDto| {
            let _ = dto.prepare();
        }),
    )
    .await
}

/// Load plans from the standalone plans.yml onto the runtime api-proxy config
/// and re-resolve users. Migrates legacy plans embedded in api-proxy.yml to
/// plans.yml the first time it runs.
async fn apply_authoritative_plans(config: &AppConfig, api_proxy: &mut ApiProxyConfig, resolve_env: bool) {
    let plans_path = {
        let paths = config.paths.load();
        plans_file_path(paths.api_proxy_file_path.as_str())
    };
    let plans_path_str = plans_path.to_string_lossy().to_string();
    match read_plans_file(&plans_path_str, resolve_env) {
        Ok(Some(plans_dto)) => install_plans(api_proxy, &plans_dto),
        Ok(None) => {
            if let Some(legacy_plans) =
                read_legacy_api_proxy_plans(&config.paths.load().api_proxy_file_path, resolve_env)
            {
                // Validated on every read mode: an invalid plans.yml would drop all plans on the next start.
                let mut migrated = PlansConfigDto { plans: legacy_plans };
                if let Err(err) = migrated.prepare() {
                    error!("Legacy plans in api-proxy.yml were not migrated: {err}");
                    return;
                }
                if !auto_write_allowed(config, &plans_path, "user plans from api-proxy.yml") {
                    install_plans(api_proxy, &migrated);
                    return;
                }
                let backup_dir = {
                    let cfg = config.config.load();
                    cfg.get_backup_dir().to_string()
                };
                match save_plans(&plans_path_str, &backup_dir, &migrated).await {
                    Ok(()) => {
                        info!("Migrated {} user plan(s) from api-proxy.yml to {plans_path_str}", migrated.plans.len());
                    }
                    Err(err) => error!("Failed to migrate plans to {plans_path_str}: {err}"),
                }
                install_plans(api_proxy, &migrated);
            }
        }
        Err(err) => error!("{err}"),
    }
}

/// Whether a migration or background task may update `file` on its own.
/// Explicit saves do not ask. A refused `change` is logged once per file.
pub fn auto_write_allowed(config: &AppConfig, file: &Path, change: &'static str) -> bool {
    static REPORTED: LazyLock<Mutex<HashSet<(PathBuf, &'static str)>>> = LazyLock::new(Mutex::default);
    if !config.config.load().config_auto_write_disabled {
        return true;
    }
    let first = REPORTED.lock().unwrap_or_else(PoisonError::into_inner).insert((file.to_path_buf(), change));
    if first {
        warn!("auto_write_config_files is off, {} was not updated: {change}", file.display());
    }
    false
}

fn install_plans(api_proxy: &mut ApiProxyConfig, plans: &PlansConfigDto) {
    api_proxy.set_plans(plans.plans.iter().map(|plan| Arc::new(UserPlan::from(plan))).collect());
}

/// Read legacy plans still embedded in api-proxy.yml (pre plans.yml split).
fn read_legacy_api_proxy_plans(api_proxy_file: &str, resolve_env: bool) -> Option<Vec<UserPlanDto>> {
    #[derive(serde::Deserialize)]
    struct LegacyApiProxyPlans {
        #[serde(default)]
        plans: Vec<UserPlanDto>,
    }
    let file = open_file(Path::new(api_proxy_file)).ok()?;
    let parsed: Result<LegacyApiProxyPlans, _> = shared::utils::yaml_from_reader(config_file_reader(file, resolve_env));
    match parsed {
        Ok(dto) if !dto.plans.is_empty() => Some(dto.plans),
        _ => None,
    }
}

pub async fn save_main_config(file_path: &str, backup_dir: &str, config: &ConfigDto) -> Result<(), TuliproxError> {
    env_references::save_preserving_env(
        file_path,
        backup_dir,
        config,
        "config.yml",
        "config",
        Arc::new(|dto: &mut ConfigDto| {
            let _ = dto.prepare(false);
        }),
    )
    .await
}

async fn save_sources_config(
    file_path: &str,
    backup_dir: &str,
    config: &SourcesConfigDto,
    prepared_templates: Option<&[PatternTemplate]>,
) -> Result<(), TuliproxError> {
    // Both sides prepare with the templates of the save path. Without them
    // an input that uses a template from template.yml stops the preparation
    // of every later input.
    let templates = prepared_templates.map(<[PatternTemplate]>::to_vec);
    env_references::save_preserving_env(
        file_path,
        backup_dir,
        config,
        "source.yml",
        "sources-config",
        Arc::new(move |dto: &mut SourcesConfigDto| {
            let _ = dto.prepare(false, None, templates.as_deref());
        }),
    )
    .await
}

pub async fn save_templates_config(
    file_path: &str,
    backup_dir: &str,
    config: &TemplateDefinitionDto,
) -> Result<(), TuliproxError> {
    write_config_file(file_path, backup_dir, config, TEMPLATE_FILE).await
}

/// The complete new content of the template file when a sources save moves the inline templates of
/// `source.yml` there, or `None` when there is nothing to move. The templates the file already holds
/// stay, and `${env:VAR}` references are kept as written.
/// The templates of the sources file with their env references. The other sections stay unread: an env reference in
/// The prepared templates of the save path: template.yml, the inline
/// templates of the sources file or of `dto`, and the mapping templates.
async fn prepared_templates_for_sources_persist(
    app_config: &Arc<AppConfig>,
    dto: &SourcesConfigDto,
) -> Result<(Option<Vec<PatternTemplate>>, Option<Vec<PatternTemplate>>), TuliproxError> {
    let config = app_config.config.load();
    let paths = app_config.paths.load();
    let existing_source_inline_templates =
        match parse_sources_file_from_path(Path::new(paths.sources_file_path.as_str()), true).await {
            Ok(existing_sources) => existing_sources.templates,
            Err(err) => {
                warn!("Failed to read existing source.yml for template migration '{}': {err}", paths.sources_file_path);
                None
            }
        };
    let mapping_inline_templates = if let Some(mapping_file_path) = paths.mapping_file_path.as_ref() {
        read_mappings_file_unprepared(mapping_file_path, true)?
            .map(|(_, mapping)| mapping)
            .and_then(|mapping| mapping.mappings.templates)
    } else {
        None
    };
    let source_inline_templates =
        if dto.templates.is_some() { dto.templates.as_deref() } else { existing_source_inline_templates.as_deref() };
    let template_file_path = paths.template_file_path.as_deref().or(config.template_path.as_deref());
    let template_bundle =
        read_templates(template_file_path, true, source_inline_templates, mapping_inline_templates.as_deref())?;
    Ok((template_bundle.prepared, existing_source_inline_templates))
}

/// a number does not fit the type of its field before it is resolved.
async fn read_raw_inline_templates(sources_file: &Path) -> Result<Vec<PatternTemplate>, TuliproxError> {
    #[derive(serde::Deserialize)]
    struct InlineTemplates {
        #[serde(default)]
        templates: Option<Vec<PatternTemplate>>,
    }
    let read_error = |err: &dyn std::fmt::Display| {
        TuliproxError::ConfigSource(format!("Can't read the templates of {}: {err}", sources_file.display()))
    };
    let content = fs::read(sources_file).await.map_err(|err| read_error(&err))?;
    let reader = utils::file_reader(std::io::Cursor::new(content));
    shared::utils::yaml_from_reader::<_, InlineTemplates>(reader)
        .map(|sources| sources.templates.unwrap_or_default())
        .map_err(|err| read_error(&yaml_error_without_content(&err)))
}

async fn build_templates_to_persist(
    app_config: &Arc<AppConfig>,
    dto: &SourcesConfigDto,
) -> Result<(Option<TemplateDefinitionDto>, Option<Vec<PatternTemplate>>), TuliproxError> {
    let mut new_dto = dto.clone();
    let config = app_config.config.load();
    let paths = app_config.paths.load();
    let (prepared_templates, existing_source_inline_templates) =
        prepared_templates_for_sources_persist(app_config, dto).await?;
    let template_file_path = paths.template_file_path.as_deref().or(config.template_path.as_deref());

    new_dto.prepare(true, config.get_hdhr_device_overview().as_ref(), prepared_templates.as_deref())?;

    let moved = match &dto.templates {
        Some(templates) => templates.clone(),
        None if existing_source_inline_templates.is_some() => {
            read_raw_inline_templates(Path::new(paths.sources_file_path.as_str())).await?
        }
        None => Vec::new(),
    };
    if moved.is_empty() {
        return Ok((None, prepared_templates));
    }
    let template_file = utils::resolve_template_persist_file_path(template_file_path, &paths.config_path);
    let mut templates =
        read_templates_file(&template_file, false)?.map(|(_, definition)| definition.templates).unwrap_or_default();
    templates.extend(moved);
    Ok((Some(TemplateDefinitionDto { templates }), prepared_templates))
}

pub async fn validate_source_config_for_persist(
    app_config: &Arc<AppConfig>,
    dto: &SourcesConfigDto,
) -> Result<(Option<TemplateDefinitionDto>, Option<Vec<PatternTemplate>>), TuliproxError> {
    build_templates_to_persist(app_config, dto).await
}

pub async fn persist_templates_config(
    app_config: &Arc<AppConfig>,
    template_definition: &TemplateDefinitionDto,
) -> Result<(), TuliproxError> {
    let config = app_config.config.load();
    let paths = app_config.paths.load();
    let template_file = utils::resolve_template_persist_file_path(
        paths.template_file_path.as_deref().or(config.template_path.as_deref()),
        &paths.config_path,
    );
    save_templates_config(&template_file, config.get_backup_dir().as_ref(), template_definition).await
}

/// Canonicalizes and rewrites the entire `source.yml` document.
///
/// This performs a whole-file YAML serialization: comments, blank lines, key
/// order and quoting are normalized away. It must only be used for an explicit
/// user edit (Source Editor save) or a controlled migration — never by
/// background tasks. Background mutations must go through the targeted
/// lossless patch pipeline (`api::source_yml_patch::execute_source_yml_patches`).
pub async fn replace_source_config_from_user_edit(
    app_config: &Arc<AppConfig>,
    source_file_path: Option<&Path>,
    doc: SourcesConfigDto,
) -> Result<SourcesConfigDto, TuliproxError> {
    let (prepared_templates, _) = prepared_templates_for_sources_persist(app_config, &doc).await?;
    replace_source_config_from_user_edit_with_templates(
        app_config,
        source_file_path,
        doc,
        prepared_templates.as_deref(),
    )
    .await
}

/// Like [`replace_source_config_from_user_edit`], with the prepared templates
/// of the save path already loaded. The caller loaded them once for the
/// validation and the template move, so the save must not read them again:
/// after the move the template file holds them and a second read of the
/// inline templates would duplicate every moved name.
pub async fn replace_source_config_from_user_edit_with_templates(
    app_config: &Arc<AppConfig>,
    source_file_path: Option<&Path>,
    doc: SourcesConfigDto,
    prepared_templates: Option<&[PatternTemplate]>,
) -> Result<SourcesConfigDto, TuliproxError> {
    let source_config = sanitize_sources_for_persist(doc.clone()).await;
    persist_sanitized_source_config(app_config, source_file_path, doc, &source_config, prepared_templates).await
}

async fn persist_sanitized_source_config(
    app_config: &Arc<AppConfig>,
    source_file_path: Option<&Path>,
    doc: SourcesConfigDto,
    source_config: &SourcesConfigDto,
    prepared_templates: Option<&[PatternTemplate]>,
) -> Result<SourcesConfigDto, TuliproxError> {
    let source_file = {
        source_file_path.and_then(|p| p.to_str()).map_or_else(
            || {
                let paths = app_config.paths.load();
                paths.sources_file_path.clone()
            },
            ToString::to_string,
        )
    };
    let backup_dir = {
        let config = app_config.config.load();
        config.get_backup_dir().to_string()
    };

    save_sources_config(&source_file, &backup_dir, source_config, prepared_templates).await?;
    Ok(doc)
}

pub async fn sanitize_sources_for_persist(mut source_config: SourcesConfigDto) -> SourcesConfigDto {
    source_config.templates = None;
    for input in &mut source_config.inputs {
        if input.panel_api.as_ref().is_some_and(|panel| panel.alias_pool.is_some()) {
            if let Some(aliases) = input.aliases.as_mut() {
                aliases.sort_by(|a, b| {
                    let a_ts = a.exp_date.unwrap_or(i64::MIN);
                    let b_ts = b.exp_date.unwrap_or(i64::MIN);
                    b_ts.cmp(&a_ts).then_with(|| a.name.cmp(&b.name))
                });
            }
        }
        if matches!(input.input_type, InputType::XtreamBatch | InputType::M3uBatch | InputType::StalkerBatch)
            && is_csv_file(input.url.as_str())
        {
            if let Some(aliases) = &input.aliases {
                if let Err(err) = csv_write_inputs(input.url.as_str(), aliases).await {
                    error!("Could not persist aliases to csv {}: {}", input.url, err);
                }
            }
            input.aliases = None;
        }
        input.id = 0;
        if let Some(aliases) = input.aliases.as_mut() {
            for alias in aliases {
                alias.id = 0;
            }
        }
    }
    for source in &mut source_config.sources {
        for target in &mut source.targets {
            target.id = 0;
        }
    }
    source_config
}

pub async fn persist_messaging_templates(
    app_config: &Arc<AppConfig>,
    cfg: &mut ConfigDto,
) -> Result<(), TuliproxError> {
    let templates_dir = {
        let paths = app_config.paths.load();
        PathBuf::from(&paths.config_path).join("messaging_templates")
    };

    if let Some(messaging) = &mut cfg.messaging {
        // Discord
        if let Some(discord) = &mut messaging.discord {
            for (kind, template) in &mut discord.templates {
                *template = persist_single_template("discord", Some(kind.as_str()), template, &templates_dir).await?;
            }
        }
        // Telegram
        if let Some(telegram) = &mut messaging.telegram {
            for (kind, template) in &mut telegram.templates {
                *template = persist_single_template("telegram", Some(kind.as_str()), template, &templates_dir).await?;
            }
        }
        // Rest
        if let Some(rest) = &mut messaging.rest {
            for (kind, template) in &mut rest.templates {
                *template = persist_single_template("rest", Some(kind.as_str()), template, &templates_dir).await?;
            }
        }
        // Pushover
        if let Some(pushover) = &mut messaging.pushover {
            for (kind, template) in &mut pushover.templates {
                *template = persist_single_template("pushover", Some(kind.as_str()), template, &templates_dir).await?;
            }
        }
    }
    Ok(())
}

async fn persist_single_template(
    prefix: &str,
    event_key: Option<&str>,
    template: &str,
    templates_dir: &Path,
) -> Result<String, TuliproxError> {
    if template.is_empty() || is_uri(template) {
        return Ok(template.to_string());
    }

    // Only coerce existing files strictly inside `templates_dir` to file:// URLs;
    // any other existing path stays a literal template string.
    if tokio::fs::metadata(template).await.is_ok() {
        let candidate = PathBuf::from(template);
        let dir = templates_dir.to_path_buf();
        if let Some(canonical_path) =
            tokio::task::spawn_blocking(move || tuliprox_core::utils::resolve_contained_existing_file(&candidate, &dir))
                .await
                .ok()
                .flatten()
        {
            if let Ok(url) = Url::from_file_path(&canonical_path) {
                return Ok(url.to_string());
            }
        }
        return Ok(template.to_string());
    }

    // It's a raw string, persist it
    if !file_exists_async(templates_dir).await {
        tokio::fs::create_dir_all(templates_dir).await.map_err(|e| {
            TuliproxError::Config(format!(
                "Messaging templates dir: failed to create dir: {} {e}",
                templates_dir.display()
            ))
        })?;
    }

    // Persist under the canonical event id where the key resolves to one,
    // so a config written with a legacy `MsgKind` name still lands on the
    // filename the registry will look for.
    let filename = event_key.map_or_else(
        || concat_string!(prefix, "_default.templ"),
        |key| {
            shared::model::notification::EventId::from_wire(key).map_or_else(
                || concat_string!(prefix, "_", &key.replace('.', "_"), ".templ"),
                |id| id.template_filename(prefix),
            )
        },
    );

    let file_path = templates_dir.join(filename);
    fs::write(&file_path, template)
        .await
        .map_err(|e| TuliproxError::Config(format!("Failed to write template file: {e}")))?;

    Url::from_file_path(&file_path).map(|u| u.to_string()).map_err(|()| {
        TuliproxError::Config(format!("Failed to convert persisted path to file URL: {}", file_path.display()))
    })
}

// ---- API user migration (config file <-> user database) ----
//
// Was a method on `ApiProxyConfig`, then briefly a repository module. It writes
// the api-proxy config file, so it belongs with the rest of the configuration
// bootstrap; living in `repository` made that layer call back into this one.

/// Adds the accounts and music ids that `candidate` took from the user DB to
/// the file users and returns whether anything changed. `candidate` starts
/// with the file users in file order, so entries match by position; names can
/// be env references here.
fn add_stored_users(file_users: &mut Vec<TargetUserDto>, candidate: &[TargetUser]) -> bool {
    let mut changed = false;
    for (index, target) in candidate.iter().enumerate() {
        let Some(file_target) = file_users.get_mut(index) else {
            file_users.push(TargetUserDto::from(target));
            changed = true;
            continue;
        };
        for (index, credential) in target.credentials.iter().enumerate() {
            let Some(file_credential) = file_target.credentials.get_mut(index) else {
                file_target.credentials.push(credential.as_ref().into());
                changed = true;
                continue;
            };
            let has_id = file_credential.music_id.as_deref().is_some_and(|id| !resolve_env_var(id).trim().is_empty());
            if !has_id && credential.normalized_music_id().is_some() {
                file_credential.music_id.clone_from(&credential.music_id);
                changed = true;
            }
        }
    }
    changed
}

/// Whether the users as written in the file are the loaded ones, in the
/// same order and with every field equal. `file_users` come from the same
/// bytes through the resolving reader, as the loaded config does, so an
/// env value expands before parsing on both sides. A policy-only edit (for
/// example `proxy_by_network`) must fail this guard like a credential
/// edit does, or the move would overwrite it with the loaded state.
fn same_users(file_users: &[TargetUserDto], loaded: &ApiProxyConfig) -> bool {
    // Both sides take the same way: plans resolved, normalized, and written, which leaves blank fields out.
    let written = |mut users: Vec<TargetUser>| {
        loaded.resolve_target_users(&mut users);
        let mut users: Vec<TargetUserDto> = users.iter().map(TargetUserDto::from).collect();
        let mut credentials = users.iter_mut().flat_map(|user| user.credentials.iter_mut());
        let is_valid = credentials.all(|user| user.prepare_with_templates(loaded.templates.as_deref()).is_ok());
        is_valid.then(|| serde_json::to_value(&users).ok()).flatten()
    };
    let mut file = file_users.to_vec();
    let mut credentials = file.iter_mut().flat_map(|user| user.credentials.iter_mut());
    if !credentials.all(|user| user.prepare_with_templates(loaded.templates.as_deref()).is_ok()) {
        return false;
    }
    let file = written(file.iter().map(TargetUser::from).collect());
    file.is_some() && file == written(loaded.user.clone())
}

// we have the option to store user in the config file or in the user_db
// When we switch from one to other we need to migrate the existing data.
/// # Panics
pub async fn migrate_api_user(api_proxy: &mut ApiProxyConfig, cfg: &AppConfig, errors: &mut Vec<String>) {
    let stored_users = read_stored_users(cfg).await;
    if let Some(message) = &stored_users.load_error {
        errors.push(message.clone());
        return;
    }
    let candidate = merged_user_candidate(&api_proxy.user, &stored_users.users, api_proxy.use_user_db);
    migrate_api_user_loaded(api_proxy, cfg, errors, &stored_users, candidate).await;
}

/// Persists the merged candidate built from the one DB read of this
/// call. Strict reads validated the candidate before any write, so
/// this only moves credentials between the stores. Returns whether
/// the published list holds every configured account: a failed DB
/// load and a failed merge fallback (DB users only) do not.
async fn migrate_api_user_loaded(
    api_proxy: &mut ApiProxyConfig,
    cfg: &AppConfig,
    errors: &mut Vec<String>,
    stored_users: &StoredUsers,
    candidate: Vec<TargetUser>,
) -> bool {
    // A failed DB load was already logged. The file users stay in
    // memory and no store is rewritten on top of an unreadable DB.
    if stored_users.load_error.is_some() {
        return false;
    }
    let paths = ArcSwap::load(&cfg.paths);
    let api_proxy_file = paths.api_proxy_file_path.as_str();
    if api_proxy.use_user_db {
        // we have user defined in config file.
        // we migrate them to the db and delete them from the config file
        if !api_proxy.user.is_empty()
            && auto_write_allowed(cfg, Path::new(api_proxy_file), "move of the users to the user db")
        {
            // Guard before the merge: a file edit that landed after the
            // snapshot was taken must not be overwritten in the db with
            // the older loaded state. The unchanged file users stay in
            // the file and the next reload moves the edited state.
            if let Err(err) = read_file_users_as_written(api_proxy_file, api_proxy) {
                errors.push(err.to_string());
            } else {
                if let Err(err) = merge_api_user(cfg, &api_proxy.user).await {
                    errors.push(err.to_string());
                    let mut users = stored_users.users.clone();
                    api_proxy.resolve_target_users(&mut users);
                    api_proxy.user = users;
                    return false;
                }
                if let Err(err) = remove_users_from_file(api_proxy, cfg, api_proxy_file).await {
                    errors.push(format!("Error saving api proxy file: {err}"));
                }
            }
        }
        let mut candidate = candidate;
        api_proxy.resolve_target_users(&mut candidate);
        api_proxy.user = candidate;
    } else if stored_users.db_exists {
        // we can't have user defined in db file.
        // we need to load them and save them into the config file
        let mut candidate = candidate;
        api_proxy.resolve_target_users(&mut candidate);
        if auto_write_allowed(cfg, Path::new(api_proxy_file), "move of the user db users to the file") {
            match add_stored_users_to_file(api_proxy, cfg, api_proxy_file, &candidate).await {
                Ok(()) => {
                    let user_db_path = get_api_user_db_path(cfg);
                    backup_api_user_db_file(cfg, &user_db_path).await;
                    let _ = tokio::fs::remove_file(&user_db_path).await;
                }
                Err(err) => errors.push(format!("Error saving api proxy file: {err}")),
            }
        }
        api_proxy.user = candidate;
    }
    true
}

/// Reads api-proxy.yml without resolving `${env:VAR}`, so a migration changes
/// only its own fields. Fails when the users are not the loaded ones anymore.
fn read_file_users_as_written(
    api_proxy_file: &str,
    loaded: &ApiProxyConfig,
) -> Result<ApiProxyConfigDto, TuliproxError> {
    let bytes = std::fs::read(api_proxy_file)
        .map_err(|_| TuliproxError::ConfigApiProxy(format!("{api_proxy_file} is missing")))?;
    let dto: ApiProxyConfigDto = shared::utils::yaml_from_reader(Cursor::new(bytes.clone())).map_err(|err| {
        TuliproxError::Config(format!(
            "can't read api-proxy-config file {api_proxy_file}: {}",
            yaml_error_without_content(&err)
        ))
    })?;
    let resolved: Result<ApiProxyConfigDto, _> =
        shared::utils::yaml_from_reader(utils::EnvResolvingReader::new(utils::file_reader(Cursor::new(bytes))));
    let same = resolved.is_ok_and(|resolved| same_users(&resolved.user, loaded));
    if !same {
        return Err(TuliproxError::ConfigApiProxy(format!("{api_proxy_file} changed while its users were loaded")));
    }
    Ok(dto)
}

// Both writers below run without taking the api-proxy file lock: a reload
// already holds it around the whole read, and at startup nothing else writes.
async fn remove_users_from_file(
    api_proxy: &ApiProxyConfig,
    cfg: &AppConfig,
    api_proxy_file: &str,
) -> Result<(), TuliproxError> {
    let mut dto = read_file_users_as_written(api_proxy_file, api_proxy)?;
    dto.user = Vec::new();
    let backup_dir = cfg.config.load().get_backup_dir().into_owned();
    save_api_proxy(api_proxy_file, &backup_dir, &dto).await
}

/// `api_proxy.user` still holds the file users, `candidate` the merged list.
async fn add_stored_users_to_file(
    api_proxy: &ApiProxyConfig,
    cfg: &AppConfig,
    api_proxy_file: &str,
    candidate: &[TargetUser],
) -> Result<(), TuliproxError> {
    let mut dto = read_file_users_as_written(api_proxy_file, api_proxy)?;
    if !add_stored_users(&mut dto.user, candidate) {
        return Ok(());
    }
    let backup_dir = cfg.config.load().get_backup_dir().into_owned();
    save_api_proxy(api_proxy_file, &backup_dir, &dto).await
}

/// Saves the accounts of an API change to the store that owns them.
///
/// While automatic writes are off, loaded accounts can still sit in the other
/// store, and a deleted user or an old password would come back from there on
/// the next load. That open move is finished first with the unchanged accounts,
/// so the edit itself is a single write and a failure before it changes no
/// account. The caller holds the api-proxy file lock and publishes `api_proxy`
/// only after this succeeded.
pub async fn save_api_users(cfg: &AppConfig, api_proxy: &ApiProxyConfig) -> Result<(), TuliproxError> {
    let api_proxy_file = cfg.paths.load().api_proxy_file_path.clone();
    let backup_dir = cfg.config.load().get_backup_dir().into_owned();
    let live = cfg.api_proxy.load_full();
    if api_proxy.use_user_db {
        if let Some(live) = live.as_deref() {
            finish_move_to_user_db(cfg, live, &api_proxy_file, &backup_dir).await?;
        }
        store_api_user(cfg, &api_proxy.user).await.map_err(|err| TuliproxError::ConfigApiProxy(err.to_string()))?;
        return Ok(());
    }
    finish_move_to_file(cfg, live.as_deref(), &api_proxy_file, &backup_dir).await?;
    save_api_proxy_preserving_env(&api_proxy_file, &backup_dir, &ApiProxyConfigDto::from(api_proxy)).await
}

/// `try_exists` that reports a store it cannot look at instead of calling it absent.
async fn store_exists(path: &Path) -> Result<bool, TuliproxError> {
    fs::try_exists(path)
        .await
        .map_err(|err| TuliproxError::ConfigApiProxy(format!("Can't access {}: {err}", path.display())))
}

async fn finish_move_to_user_db(
    cfg: &AppConfig,
    live: &ApiProxyConfig,
    api_proxy_file: &str,
    backup_dir: &str,
) -> Result<(), TuliproxError> {
    if !store_exists(Path::new(api_proxy_file)).await? {
        return Ok(());
    }
    let mut dto = read_api_proxy_file(api_proxy_file, false)?
        .ok_or_else(|| TuliproxError::ConfigApiProxy(format!("Can't open {api_proxy_file}")))?;
    if !remove_live_users(&mut dto.user, &live.user) {
        return Ok(());
    }
    merge_api_user(cfg, &live.user).await.map_err(|err| TuliproxError::ConfigApiProxy(err.to_string()))?;
    save_api_proxy(api_proxy_file, backup_dir, &dto).await
}

async fn finish_move_to_file(
    cfg: &AppConfig,
    live: Option<&ApiProxyConfig>,
    api_proxy_file: &str,
    backup_dir: &str,
) -> Result<(), TuliproxError> {
    let user_db_path = get_api_user_db_path(cfg);
    if !store_exists(&user_db_path).await? {
        return Ok(());
    }
    let stored = read_stored_users(cfg).await;
    if let Some(message) = stored.load_error {
        return Err(TuliproxError::ConfigApiProxy(message));
    }
    // A db that was unreadable at the last load can hold accounts nobody has seen yet.
    let loaded: HashSet<(&str, &str)> = live
        .iter()
        .flat_map(|live| &live.user)
        .flat_map(|target| target.credentials.iter().map(|user| (target.target.as_str(), user.username.as_str())))
        .collect();
    let all_loaded = stored
        .users
        .iter()
        .all(|target| target.credentials.iter().all(|user| loaded.contains(&(&target.target, &user.username))));
    if !all_loaded {
        return Err(TuliproxError::ConfigApiProxy(format!(
            "{} holds users that are not loaded, reload the configuration first",
            user_db_path.display()
        )));
    }
    if let Some(live) = live {
        save_api_proxy_preserving_env(api_proxy_file, backup_dir, &ApiProxyConfigDto::from(live)).await?;
    }
    backup_api_user_db_file(cfg, &user_db_path).await;
    fs::remove_file(&user_db_path).await.map_err(|err| {
        TuliproxError::ConfigApiProxy(format!("Failed to remove user db {}: {err}", user_db_path.display()))
    })
}

/// Removes the loaded users from the file users. An entry added or changed in
/// the file since the last load stays. Returns whether anything was removed.
fn remove_live_users(file_users: &mut Vec<TargetUserDto>, live_users: &[TargetUser]) -> bool {
    let live: HashSet<(&str, &str, &str)> = live_users
        .iter()
        .flat_map(|target| {
            target.credentials.iter().map(|user| (target.target.trim(), user.username.trim(), user.password.trim()))
        })
        .collect();
    let mut removed = false;
    for target in file_users.iter_mut() {
        let name = resolve_env_var(&target.target);
        target.credentials.retain(|user| {
            let (username, password) = (resolve_env_var(&user.username), resolve_env_var(&user.password));
            let keep = !live.contains(&(name.trim(), username.trim(), password.trim()));
            removed |= !keep;
            keep
        });
    }
    if removed {
        file_users.retain(|target| !target.credentials.is_empty());
    }
    removed
}

/// Startup id migration: every account without a music id gets a
/// generated one, persisted to the store that owns the account
/// (`api-proxy.yml`, or the user DB while `use_user_db` is on). The
/// caller runs this only after user DB recovery and the store merge
/// finished, on the final merged account list, and only when that
/// list is complete. Persisting fills missing ids in the owning
/// store and touches nothing else; no state file is moved. A persist
/// failure only logs: the affected accounts stay without an id for
/// this run, so they have no music state access, and the migration
/// retries at the next startup. Hand-written accounts added later
/// stay without an id until the next restart or an API save.
async fn migrate_music_ids(cfg: &AppConfig, api_proxy: &mut ApiProxyConfig) {
    use tuliprox_core::model::generate_music_id;

    // An id that is not stored would differ after every restart and leave
    // orphaned music state behind, so these accounts get none.
    let missing_id = api_proxy.user.iter().flat_map(|t| &t.credentials).any(|u| u.normalized_music_id().is_none());
    let users_in_file = !api_proxy.use_user_db || !file_exists_async(&get_api_user_db_path(cfg)).await;
    if users_in_file && missing_id {
        let api_proxy_file = cfg.paths.load().api_proxy_file_path.clone();
        if !auto_write_allowed(cfg, Path::new(&api_proxy_file), "music ids, accounts without one have no music state") {
            return;
        }
    }

    let mut taken: HashSet<String> = HashSet::new();
    for target_user in &api_proxy.user {
        for user in &target_user.credentials {
            if let Some(music_id) = user.normalized_music_id() {
                taken.insert(music_id);
            }
        }
    }
    // (target, username, music id) per account that needs an id.
    let mut planned: Vec<(String, String, String)> = Vec::new();
    for target_user in &mut api_proxy.user {
        for user in &mut target_user.credentials {
            if user.normalized_music_id().is_some() {
                continue;
            }
            let mut music_id = generate_music_id();
            while !taken.insert(music_id.clone()) {
                music_id = generate_music_id();
            }
            Arc::make_mut(user).music_id = Some(music_id.clone());
            planned.push((target_user.target.clone(), user.username.clone(), music_id));
        }
    }
    if planned.is_empty() {
        return;
    }
    let persist_result = if api_proxy.use_user_db {
        tuliprox_repository::set_missing_music_ids(cfg, &planned).await.map_err(|err| err.to_string())
    } else {
        persist_music_ids_to_yaml(cfg, &planned).await
    };
    let applied: HashMap<(String, String), String> = match persist_result {
        Ok(applied) => applied.into_iter().map(|(target, username, music_id)| ((target, username), music_id)).collect(),
        Err(err) => {
            let usernames: Vec<&str> = planned.iter().map(|(_, username, _)| username.as_str()).collect();
            error!(
                "Music id migration could not persist for user(s) {}; they have no music state access \
                 until the next startup assigns their ids: {err}",
                usernames.join(", ")
            );
            for target_user in &mut api_proxy.user {
                for user in &mut target_user.credentials {
                    if planned
                        .iter()
                        .any(|(target, username, _)| *target == target_user.target && username == &user.username)
                    {
                        Arc::make_mut(user).music_id = None;
                    }
                }
            }
            return;
        }
    };
    let mut assigned: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    for target_user in &mut api_proxy.user {
        for user in &mut target_user.credentials {
            let key = (target_user.target.clone(), user.username.clone());
            if let Some(final_id) = applied.get(&key) {
                Arc::make_mut(user).music_id = Some(final_id.clone());
                assigned.push(user.username.clone());
            } else if planned.iter().any(|(target, username, _)| *target == key.0 && *username == key.1) {
                Arc::make_mut(user).music_id = None;
                failed.push(user.username.clone());
            }
        }
    }
    if !assigned.is_empty() {
        info!("Assigned music ids to user(s) {}", assigned.join(", "));
    }
    if !failed.is_empty() {
        error!(
            "Music id migration found no stored row for user(s) {}; they have no music state access \
             until the next startup assigns their ids",
            failed.join(", ")
        );
    }
}

/// Fills the planned ids into the YAML file DTO and saves it back.
/// Only credentials without an id change; a credential that already
/// carries one keeps it and that id comes back as applied. Runs
/// under the api-proxy file lock. Returns the applied
/// `(target, username, music_id)` rows.
async fn persist_music_ids_to_yaml(
    cfg: &AppConfig,
    planned: &[(String, String, String)],
) -> Result<Vec<(String, String, String)>, String> {
    let paths = ArcSwap::load(&cfg.paths);
    let api_proxy_file = paths.api_proxy_file_path.clone();
    let config = ArcSwap::load(&cfg.config);
    let backup_dir = config.get_backup_dir();
    let _lock = cfg.file_locks.write_lock(Path::new(&api_proxy_file)).await;
    let mut dto = read_api_proxy_file(&api_proxy_file, false)
        .map_err(|err| err.to_string())?
        .ok_or_else(|| format!("api-proxy file {api_proxy_file} is missing"))?;
    let mut applied: Vec<(String, String, String)> = Vec::new();
    let mut changed = false;
    for (target, username, music_id) in planned {
        // Several blocks can carry the same target with different
        // usernames; the credential lives in exactly one of them.
        let mut found = None;
        for target_user in dto.user.iter_mut().filter(|target_user| &target_user.target == target) {
            if let Some(credential) = target_user.credentials.iter_mut().find(|cred| &cred.username == username) {
                found = Some(credential);
                break;
            }
        }
        let Some(credential) = found else { continue };
        let existing =
            credential.music_id.as_deref().map(str::trim).filter(|value| !value.is_empty()).map(str::to_string);
        let final_id = if let Some(existing) = existing {
            existing
        } else {
            credential.music_id = Some(music_id.clone());
            changed = true;
            music_id.clone()
        };
        applied.push((target.clone(), username.clone(), final_id));
    }
    if changed {
        save_api_proxy(&api_proxy_file, backup_dir.as_ref(), &dto).await.map_err(|err| err.to_string())?;
    }
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::{
        get_batch_aliases, prepare_sources_batch, read_config_file, sanitize_sources_for_persist, write_config_file,
        write_config_text_file,
    };
    use shared::{
        model::{ConfigInputAliasDto, ConfigInputDto, ConfigPaths, InputType, SourcesConfigDto},
        utils::Internable,
    };
    use std::path::Path;
    use tempfile::tempdir;
    use tuliprox_core::{
        model::Config,
        utils::{resolve_env_var, FailoverSource},
    };

    #[test]
    fn a_config_with_the_old_download_block_says_what_to_rename() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.yml");
        std::fs::write(&path, "video:\n  download:\n    directory: /data/downloads\n").expect("write config");

        let error = read_config_file(path.to_str().expect("utf-8 path"), false, false)
            .expect_err("the old block is refused")
            .to_string();

        assert!(error.contains("`video.download` is now `video.recording`"), "{error}");
    }

    #[tokio::test]
    async fn api_proxy_template_failure_propagates_and_preserves_active_config(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use super::*;

        let dir = tempdir()?;
        let sources_path = dir.path().join("source.yml");
        let template_path = dir.path().join("template.yml");
        let proxy_path = dir.path().join("api-proxy.yml");
        fs::write(&sources_path, "inputs: []\nsources: []\n").await?;
        fs::write(&template_path, "templates: [").await?;
        fs::write(&proxy_path, serde_saphyr::to_string(&ApiProxyConfigDto::default())?).await?;
        let paths = ConfigPaths {
            home_path: String::new(),
            config_path: dir.path().to_string_lossy().into_owned(),
            storage_path: String::new(),
            config_file_path: String::new(),
            sources_file_path: sources_path.to_string_lossy().into_owned(),
            mapping_file_path: None,
            mapping_files_used: None,
            template_file_path: Some(template_path.to_string_lossy().into_owned()),
            template_files_used: None,
            failover_file_path: None,
            api_proxy_file_path: proxy_path.to_string_lossy().into_owned(),
            custom_stream_response_path: None,
        };
        assert!(read_api_proxy_file_with_templates(&paths.api_proxy_file_path, false, None)?.is_some());
        let active = Arc::new(ApiProxyConfig::default());
        let config = AppConfig {
            config: Arc::new(ArcSwap::from_pointee(Config::default())),
            sources: Arc::new(ArcSwap::from_pointee(SourcesConfig::default())),
            hdhomerun: Arc::new(ArcSwapAny::default()),
            plugins: Arc::default(),
            api_proxy: Arc::new(ArcSwapAny::from(Some(Arc::clone(&active)))),
            paths: Arc::new(ArcSwap::from_pointee(paths)),
            file_locks: Arc::new(FileLockManager::default()),
            custom_stream_response: Arc::new(ArcSwapAny::default()),
            access_token_secret: [0; 32],
            encrypt_secret: [0; 16],
            media_tools: Arc::new(MediaToolCapabilities::new()),
            failover: Arc::default(),
        };
        for resolve_env in [false, true] {
            assert!(read_api_proxy(&config, resolve_env).await.is_err());
            assert!(read_api_proxy_config(&config, resolve_env).await.is_err());
            let Some(retained) = config.api_proxy.load_full() else {
                return Err("active API-proxy configuration was cleared".into());
            };
            assert!(Arc::ptr_eq(&active, &retained));
        }
        Ok(())
    }

    #[tokio::test]
    async fn user_filter_templates_resolve_env_in_all_sources() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let sources_path = dir.path().join("source.yml");
        let mapping_path = dir.path().join("mapping.yml");
        let template_path = dir.path().join("template.yml");
        tokio::fs::write(
            &sources_path,
            r"
inputs: []
sources: []
templates:
  - name: source_group
    value: '${env:PATH}'
",
        )
        .await?;
        tokio::fs::write(
            &mapping_path,
            r"
mappings:
  templates:
    - name: mapping_group
      value: '${env:PATH}'
  mapping: []
",
        )
        .await?;
        tokio::fs::write(
            &template_path,
            r"
templates:
  - name: file_group
    value: '${env:PATH}'
  - name: combined
    value: '!source_group!'
",
        )
        .await?;
        let paths = shared::model::ConfigPaths {
            home_path: String::new(),
            config_path: dir.path().to_string_lossy().into_owned(),
            storage_path: String::new(),
            config_file_path: String::new(),
            sources_file_path: sources_path.to_string_lossy().into_owned(),
            mapping_file_path: Some(mapping_path.to_string_lossy().into_owned()),
            mapping_files_used: None,
            template_file_path: Some(template_path.to_string_lossy().into_owned()),
            template_files_used: None,
            failover_file_path: None,
            api_proxy_file_path: String::new(),
            custom_stream_response_path: None,
        };
        let Some(templates) =
            super::load_prepared_global_templates(&paths, &tuliprox_core::model::Config::default()).await?
        else {
            return Err("missing templates".into());
        };
        let expected = std::env::var("PATH")?;
        for name in ["source_group", "mapping_group", "file_group", "combined"] {
            let Some(template) = templates.iter().find(|template| template.name == name) else {
                return Err(format!("missing template {name}").into());
            };
            assert_eq!(template.value.to_string(), expected);
            let raw = format!(r#"Group = "!{name}!""#);
            let mut credential =
                shared::model::ProxyUserCredentialsDto { filter: Some(raw.clone()), ..Default::default() };
            credential.prepare_with_templates(Some(&templates))?;
            assert_eq!(credential.filter.as_deref(), Some(raw.as_str()));
        }
        Ok(())
    }

    #[tokio::test]
    async fn curation_item_limits_survive_source_load_sanitize_save_reload() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("source.yml");
        let document = r"
inputs: []
sources:
  - inputs: []
    targets:
      - name: discovery
        enabled: false
        output:
          - type: xtream
        curation:
          enabled: false
          tmdb:
            enabled: false
            api:
              access_token: synthetic-test-token
            trending:
              - kind: movie
                time_window: week
                limit: 37
                create_xtream_category: false
                category_name: Saved label
              - kind: tv
                time_window: day
                limit: 100
              - kind: movie
                time_window: day
";
        tokio::fs::write(&path, document).await.unwrap();
        let dto = super::parse_sources_file_from_path(&path, false).await.unwrap();
        let expected = dto.sources[0].targets[0].curation.clone();
        let sanitized = sanitize_sources_for_persist(dto).await;
        super::save_sources_config(
            path.to_str().unwrap(),
            dir.path().join("backup").to_str().unwrap(),
            &sanitized,
            None,
        )
        .await
        .unwrap();
        let restored = super::parse_sources_file_from_path(&path, false).await.unwrap();
        assert_eq!(restored.sources[0].targets[0].curation, expected);
        let yaml = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(yaml.contains("limit: 37"));
        assert!(!yaml.contains("limit: 100"));
        tokio::fs::write(&path, document.replace("limit: 37", "scope: first_page")).await.unwrap();
        assert!(super::parse_sources_file_from_path(&path, false).await.is_err());
    }

    #[test]
    #[allow(clippy::manual_unwrap_or_default)]
    fn test_resolve() {
        // Use PATH which exists on both Windows and Unix
        let resolved = resolve_env_var("${env:PATH}");
        let expected = match std::env::var("PATH") {
            Ok(value) => value,
            Err(_) => String::new(),
        };
        assert_eq!(resolved, expected);
    }

    #[tokio::test]
    async fn batch_provider_scheme_returns_clear_error() {
        let result = get_batch_aliases(InputType::XtreamBatch, "provider://my_provider").await;
        let err = result.expect_err("provider:// must not be accepted for batch inputs");
        assert!(err.to_string().contains("does not support provider:// URLs"));
    }

    #[tokio::test]
    async fn prepare_sources_batch_skips_csv_for_non_batch_url_even_with_batch_type() {
        let mut sources = SourcesConfigDto {
            inputs: vec![ConfigInputDto {
                name: "input_http_aliases".intern(),
                input_type: InputType::XtreamBatch,
                url: "http://localhost:3001".to_string(),
                username: Some("user".to_string()),
                password: Some("pass".to_string()),
                ..ConfigInputDto::default()
            }],
            ..SourcesConfigDto::default()
        };

        prepare_sources_batch(&mut sources, false)
            .await
            .expect("non-batch URL must not be treated as CSV batch source");

        assert_eq!(sources.inputs[0].input_type, InputType::Xtream);
    }

    #[tokio::test]
    async fn stalker_batch_loads_and_persists_csv_aliases() {
        let dir = tempdir().expect("temp dir");
        let path = dir.path().join("stalker.csv");
        std::fs::write(&path, "#name;username;password;url;max_connections\nalias;user;pass;http://portal.example;1\n")
            .expect("write csv");

        let (_, aliases) = get_batch_aliases(InputType::StalkerBatch, path.to_string_lossy().as_ref())
            .await
            .expect("read batch")
            .expect("stalker batch aliases");
        assert_eq!(aliases.len(), 1);

        let sources = SourcesConfigDto {
            inputs: vec![ConfigInputDto {
                input_type: InputType::StalkerBatch,
                url: path.to_string_lossy().into_owned(),
                aliases: Some(vec![ConfigInputAliasDto { name: "updated".intern(), ..Default::default() }]),
                ..Default::default()
            }],
            ..Default::default()
        };
        let sanitized = sanitize_sources_for_persist(sources).await;
        assert!(sanitized.inputs[0].aliases.is_none());
        assert!(std::fs::read_to_string(path).expect("read persisted csv").contains("updated"));
    }

    #[tokio::test]
    async fn a_linked_auto_guide_uses_the_account_of_a_later_batch_input() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("accounts.csv");
        std::fs::write(&path, "#name;username;password;url;max_connections\nfirst;user;pass;http://portal.example;1\n")
            .expect("write csv");
        let yaml = format!(
            r#"
epg_sources:
  - {{name: portal, url: auto, input: accounts}}
inputs:
  - name: tv
    type: m3u
    url: http://tv.example/tv.m3u
    epg: {{sources: [{{source: portal, priority: -1}}]}}
  - name: accounts
    type: xtream
    url: "batch://{}"
sources: []
"#,
            path.display().to_string().replace('\\', "/")
        );
        let mut sources: SourcesConfigDto = shared::utils::yaml_from_str(&yaml).expect("sources");
        let written = sources.clone();

        prepare_sources_batch(&mut sources, true).await.expect("prepared");

        let guide = &sources.inputs[0].epg.as_ref().expect("epg").t_sources[0];
        assert_eq!(guide.url, "http://portal.example/xmltv.php?username=user&password=pass");
        assert_eq!((guide.t_input.as_deref(), guide.priority), (Some("accounts"), -1));
        // What a save writes has no resolved address.
        let epg_yaml = |sources: &SourcesConfigDto| serde_saphyr::to_string(&sources.epg_sources).expect("yaml");
        assert_eq!(epg_yaml(&sources), epg_yaml(&written));
    }

    #[tokio::test]
    async fn config_write_stops_when_backup_fails() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let config_path = dir.path().join("source.yml");
        let invalid_backup_dir = dir.path().join("not-a-directory");
        tokio::fs::write(&config_path, "old").await?;
        tokio::fs::write(&invalid_backup_dir, "file").await?;

        let result = write_config_file(
            config_path.to_string_lossy().as_ref(),
            invalid_backup_dir.to_string_lossy().as_ref(),
            &"new",
            "source.yml",
        )
        .await;

        assert!(result.is_err());
        assert_eq!(tokio::fs::read_to_string(config_path).await?, "old");
        Ok(())
    }

    #[tokio::test]
    async fn text_write_identical_content_is_noop() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let path = dir.path().join("source.yml");
        tokio::fs::write(&path, "same content").await?;

        let written = write_config_text_file(
            path.to_string_lossy().as_ref(),
            dir.path().join("backup").to_string_lossy().as_ref(),
            "same content",
            "source.yml",
            None,
        )
        .await?;

        assert!(!written);
        assert_eq!(tokio::fs::read_to_string(&path).await?, "same content");
        Ok(())
    }

    #[tokio::test]
    async fn text_write_replaces_content_and_creates_backup() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let path = dir.path().join("source.yml");
        let backup_dir = dir.path().join("backup");
        tokio::fs::write(&path, "old content").await?;

        let written = write_config_text_file(
            path.to_string_lossy().as_ref(),
            backup_dir.to_string_lossy().as_ref(),
            "new content",
            "source.yml",
            None,
        )
        .await?;

        assert!(written);
        assert_eq!(tokio::fs::read_to_string(&path).await?, "new content");
        let mut backups: Vec<_> = std::fs::read_dir(&backup_dir)?
            .filter_map(std::result::Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("source.yml-"))
            .map(|entry| entry.path())
            .collect();
        backups.sort();
        assert_eq!(backups.len(), 1);
        assert_eq!(tokio::fs::read_to_string(&backups[0]).await?, "old content");
        Ok(())
    }

    #[tokio::test]
    async fn text_write_preserves_crlf_and_unicode() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let path = dir.path().join("source.yml");
        let content = "key: \"héllo wörld\"\r\nother: value\r\n";
        tokio::fs::write(&path, "placeholder").await?;

        write_config_text_file(
            path.to_string_lossy().as_ref(),
            dir.path().join("backup").to_string_lossy().as_ref(),
            content,
            "source.yml",
            None,
        )
        .await?;

        assert_eq!(tokio::fs::read_to_string(&path).await?, content);
        Ok(())
    }

    #[tokio::test]
    async fn text_write_revision_conflict_leaves_file_untouched() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let path = dir.path().join("source.yml");
        tokio::fs::write(&path, "original").await?;
        let stale_revision = blake3::hash(b"different content");

        let result = write_config_text_file(
            path.to_string_lossy().as_ref(),
            dir.path().join("backup").to_string_lossy().as_ref(),
            "patched",
            "source.yml",
            Some(stale_revision),
        )
        .await;

        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("changed while an internal patch was being prepared"));
        assert_eq!(tokio::fs::read_to_string(&path).await?, "original");
        Ok(())
    }

    #[tokio::test]
    async fn text_write_matching_revision_succeeds() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let path = dir.path().join("source.yml");
        tokio::fs::write(&path, "original").await?;
        let revision = blake3::hash(b"original");

        let written = write_config_text_file(
            path.to_string_lossy().as_ref(),
            dir.path().join("backup").to_string_lossy().as_ref(),
            "patched",
            "source.yml",
            Some(revision),
        )
        .await?;

        assert!(written);
        assert_eq!(tokio::fs::read_to_string(&path).await?, "patched");
        Ok(())
    }

    #[tokio::test]
    async fn text_write_matching_revision_and_identical_content_is_noop() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let path = dir.path().join("source.yml");
        tokio::fs::write(&path, "original").await?;
        let revision = blake3::hash(b"original");

        let written = write_config_text_file(
            path.to_string_lossy().as_ref(),
            dir.path().join("backup").to_string_lossy().as_ref(),
            "original",
            "source.yml",
            Some(revision),
        )
        .await?;

        assert!(!written);
        assert!(!dir.path().join("backup").exists());
        Ok(())
    }

    #[tokio::test]
    async fn text_write_missing_destination_is_a_revision_conflict() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let path = dir.path().join("source.yml");
        let revision = blake3::hash(b"original");

        let result = write_config_text_file(
            path.to_string_lossy().as_ref(),
            dir.path().join("backup").to_string_lossy().as_ref(),
            "patched",
            "source.yml",
            Some(revision),
        )
        .await;

        assert!(result.is_err());
        assert!(!path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn text_write_preserves_missing_final_newline() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        let path = dir.path().join("source.yml");
        tokio::fs::write(&path, "old\n").await?;

        write_config_text_file(
            path.to_string_lossy().as_ref(),
            dir.path().join("backup").to_string_lossy().as_ref(),
            "key: value",
            "source.yml",
            None,
        )
        .await?;

        assert_eq!(tokio::fs::read_to_string(&path).await?, "key: value");
        Ok(())
    }

    fn failover_test_paths(config_dir: &Path, cli_failover: Option<&str>) -> ConfigPaths {
        ConfigPaths {
            home_path: String::new(),
            config_path: config_dir.to_string_lossy().into_owned(),
            storage_path: String::new(),
            config_file_path: String::new(),
            sources_file_path: String::new(),
            mapping_file_path: None,
            mapping_files_used: None,
            template_file_path: None,
            template_files_used: None,
            failover_file_path: cli_failover.map(str::to_string),
            api_proxy_file_path: String::new(),
            custom_stream_response_path: None,
        }
    }

    const FAILOVER_SECTION_YAML: &str =
        "version: 1\ntargets:\n  - target: Main\n    excluded:\n      - { input: a, stream_id: \"1\" }\n";

    #[test]
    fn failover_overrides_prefer_cli_path_over_config_path() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        std::fs::write(dir.path().join("cli.yml"), FAILOVER_SECTION_YAML)?;
        std::fs::write(dir.path().join("configured.yml"), "version: 1\ntargets: []\n")?;
        let config = Config { failover_path: Some("configured.yml".to_string()), ..Config::default() };

        let from_config = super::read_failover_overrides(&failover_test_paths(dir.path(), None), &config, true);
        assert!(from_config.sections.is_empty());
        assert_eq!(from_config.files_used, vec![dir.path().join("configured.yml")]);

        let from_cli = super::read_failover_overrides(&failover_test_paths(dir.path(), Some("cli.yml")), &config, true);
        assert!(from_cli.error.is_none());
        assert!(from_cli.sections.contains_key("Main"));
        Ok(())
    }

    #[test]
    fn failover_overrides_load_error_is_fail_open() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempdir()?;
        std::fs::write(dir.path().join("failover.yml"), "version: 9\ntargets: []\n")?;

        let overrides =
            super::read_failover_overrides(&failover_test_paths(dir.path(), None), &Config::default(), true);

        assert!(overrides.sections.is_empty());
        assert!(overrides.error.as_deref().is_some_and(|error| error.contains("version")));
        assert_eq!(overrides.source, Some(FailoverSource::File(dir.path().join("failover.yml"))));
        Ok(())
    }

    #[tokio::test]
    async fn migrate_api_user_preserves_player_features_both_directions() {
        let temp_dir = tempdir().expect("temp dir");
        let config_dir = temp_dir.path().join("config");
        let home_dir = config_dir.join("home");
        tokio::fs::create_dir_all(&home_dir).await.expect("home dir");

        let config_yml = r"
storage_dir: data
api:
  host: 0.0.0.0
  port: 8901
";
        let source_yml = r#"
inputs:
  - name: demo
    type: m3u
    url: http://provider.example/test.m3u
sources:
  - inputs: [demo]
    targets:
      - name: default
        filter: 'Group ~ ".*"'
        output:
          - type: m3u
"#;
        tokio::fs::create_dir_all(&config_dir).await.expect("config dir");
        tokio::fs::write(config_dir.join("config.yml"), config_yml).await.expect("config file");
        tokio::fs::write(config_dir.join("source.yml"), source_yml).await.expect("source file");

        let mut paths = ConfigPaths {
            home_path: home_dir.to_string_lossy().to_string(),
            config_path: config_dir.to_string_lossy().to_string(),
            storage_path: String::new(),
            config_file_path: config_dir.join("config.yml").to_string_lossy().to_string(),
            sources_file_path: config_dir.join("source.yml").to_string_lossy().to_string(),
            mapping_file_path: None,
            mapping_files_used: None,
            template_file_path: None,
            template_files_used: None,
            failover_file_path: None,
            api_proxy_file_path: config_dir.join("api-proxy.yml").to_string_lossy().to_string(),
            custom_stream_response_path: None,
        };

        let app_config = super::read_initial_app_config(&mut paths, true, true, false).await.expect("app config");

        let player_features = shared::model::PlayerFeaturesDto {
            source_switch: Some(true),
            joinable_streams: Some(false),
            ..Default::default()
        };

        let mut user_cred = tuliprox_core::model::ProxyUserCredentials::default();
        user_cred.username = "tester".to_string();
        user_cred.password = "password123".to_string();
        user_cred.raw_player_features = Some(player_features.clone());

        let target_user = tuliprox_core::model::TargetUser {
            target: "default".to_string(),
            credentials: vec![std::sync::Arc::new(user_cred)],
        };

        let mut api_proxy = tuliprox_core::model::ApiProxyConfig {
            use_user_db: true,
            user: vec![target_user],
            ..tuliprox_core::model::ApiProxyConfig::default()
        };

        let mut errors = Vec::new();
        // 1. Migrate into user_db
        let proxy_file = config_dir.join("api-proxy.yml").to_string_lossy().to_string();
        let backup_dir = config_dir.join("backup").to_string_lossy().to_string();
        let written = shared::model::ApiProxyConfigDto::from(&api_proxy);
        super::save_api_proxy(&proxy_file, &backup_dir, &written).await.expect("write api-proxy.yml");
        super::migrate_api_user(&mut api_proxy, &app_config, &mut errors).await;
        assert!(errors.is_empty(), "migrate to db errors: {errors:?}");
        assert_eq!(api_proxy.user.len(), 1);
        assert_eq!(api_proxy.user[0].credentials[0].raw_player_features, Some(player_features.clone()));

        let mut raw = super::read_api_proxy_file(&proxy_file, false).expect("raw read").expect("found");
        assert!(raw.user.is_empty(), "the users moved to the db: {:?}", raw.user);

        // 2. Switch use_user_db to false in the file and migrate back, as a reload does
        raw.use_user_db = false;
        super::save_api_proxy(&proxy_file, &backup_dir, &raw).await.expect("write api-proxy.yml");
        let mut api_proxy = tuliprox_core::model::ApiProxyConfig::from(&raw);
        super::migrate_api_user(&mut api_proxy, &app_config, &mut errors).await;
        assert!(errors.is_empty(), "migrate to config errors: {errors:?}");
        assert_eq!(api_proxy.user.len(), 1);
        assert_eq!(api_proxy.user[0].credentials[0].raw_player_features, Some(player_features.clone()));
        let raw = super::read_api_proxy_file(&proxy_file, false).expect("raw read").expect("found");
        assert_eq!(raw.user.len(), 1);
        assert_eq!(raw.user[0].credentials[0].username, "tester");
        assert_eq!(raw.user[0].credentials[0].player_features, Some(player_features));
        assert!(!tuliprox_repository::get_api_user_db_path(&app_config).exists());
    }

    #[tokio::test]
    async fn missing_api_proxy_file_never_drops_the_user_db() {
        let dir = tempdir().expect("temp dir");
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), ALICE_YAML).await;
        let mut api_proxy = super::read_api_proxy(&app_config, true).await.expect("read").expect("found");
        tuliprox_repository::store_api_user(&app_config, &api_proxy.user).await.expect("seed user db");
        tokio::fs::remove_file(&proxy_path).await.expect("remove api-proxy.yml");

        let mut errors = Vec::new();
        super::migrate_api_user(&mut api_proxy, &app_config, &mut errors).await;

        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(tuliprox_repository::get_api_user_db_path(&app_config).exists());
    }

    #[tokio::test]
    async fn users_with_another_spelling_of_the_same_policy_move() {
        let dir = tempdir().expect("temp dir");
        let yaml = format!(
            "use_user_db: true\n{ALICE_YAML}        output_clusters: \"[live, vod, series]\"\n        network_access:\n          allowed_networks: \
             [\"::ffff:10.0.0.0/104\", \"192.168.1.5/24\"]\n        proxy_by_network:\n          - networks: \
             [\"::ffff:192.168.0.0/112\"]\n            proxy: redirect\n"
        );
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        let dto = super::read_api_proxy_file(&proxy_path.to_string_lossy(), true).expect("read").expect("found");
        let mut api_proxy = tuliprox_core::model::ApiProxyConfig::from(&dto);

        let mut errors = Vec::new();
        super::migrate_api_user(&mut api_proxy, &app_config, &mut errors).await;

        assert_eq!(errors, Vec::<String>::new());
        let stored = tuliprox_repository::load_api_user(&app_config).await.expect("load user db");
        assert_eq!(stored.iter().map(|target| target.credentials.len()).sum::<usize>(), 1);
    }

    #[tokio::test]
    async fn users_with_an_env_comment_containing_a_hash_move() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_USER_NOTE", "hello #suffix");
        let yaml = format!("use_user_db: true\n{ALICE_YAML}        comment: ${{env:TULIPROX_TEST_USER_NOTE}}\n");
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        let dto = super::read_api_proxy_file(&proxy_path.to_string_lossy(), true).expect("read").expect("found");
        let mut api_proxy = tuliprox_core::model::ApiProxyConfig::from(&dto);

        let mut errors = Vec::new();
        super::migrate_api_user(&mut api_proxy, &app_config, &mut errors).await;

        assert_eq!(errors, Vec::<String>::new());
        let stored = tuliprox_repository::load_api_user(&app_config).await.expect("load user db");
        assert_eq!(stored.iter().map(|target| target.credentials.len()).sum::<usize>(), 1);
        let text = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(!text.contains("alice"), "{text}");
        std::env::remove_var("TULIPROX_TEST_USER_NOTE");
    }

    #[tokio::test]
    async fn users_with_a_plan_a_template_filter_and_blank_fields_move() {
        let dir = tempdir().expect("temp dir");
        let yaml = format!(
            "use_user_db: true\n{ALICE_YAML}        plan: family\n        comment: \"\"\n        epg_timeshift: \" \"\n        \
             filter: 'Group = \"!groups!\"'\n"
        );
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        let mut template = shared::model::PatternTemplate {
            name: "groups".to_string(),
            value: shared::model::TemplateValue::Single("Sports".to_string()),
            placeholder: String::new(),
        };
        template.prepare();
        let path = proxy_path.to_string_lossy();
        let dto = super::read_api_proxy_file_with_templates(&path, true, Some(std::slice::from_ref(&template)))
            .expect("read")
            .expect("found");
        let mut api_proxy =
            tuliprox_core::model::ApiProxyConfig::from_dto_with_templates(&dto, Some(std::sync::Arc::from([template])));
        let plan = shared::model::UserPlanDto {
            name: "family".to_string(),
            proxy: Some(shared::model::ProxyType::Reverse(None)),
            ..Default::default()
        };
        api_proxy.set_plans(vec![std::sync::Arc::new((&plan).into())]);
        assert!(super::same_users(
            &super::read_api_proxy_file(&path, false).expect("read").expect("found").user,
            &api_proxy
        ));

        let mut errors = Vec::new();
        super::migrate_api_user(&mut api_proxy, &app_config, &mut errors).await;

        assert_eq!(errors, Vec::<String>::new());
        let text = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(!text.contains("alice"), "{text}");
    }

    #[tokio::test]
    async fn a_policy_edit_that_lands_during_the_move_is_not_overwritten() {
        let dir = tempdir().expect("temp dir");
        let policy = |network: &str| {
            format!("        proxy_by_network:\n          - networks: [\"{network}\"]\n            proxy: redirect\n")
        };
        let yaml = format!("use_user_db: true\n{ALICE_YAML}{}", policy("10.0.0.0/8"));
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        let dto = super::read_api_proxy_file(&proxy_path.to_string_lossy(), true).expect("read").expect("found");
        let mut api_proxy = tuliprox_core::model::ApiProxyConfig::from(&dto);

        // The edit lands after the snapshot was taken and before the move writes.
        let edited = format!("use_user_db: true\n{}{}", ALICE_YAML, policy("172.16.0.0/12"));
        tokio::fs::write(&proxy_path, edited).await.expect("write the edit");

        let mut errors = Vec::new();
        super::migrate_api_user(&mut api_proxy, &app_config, &mut errors).await;

        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("changed while its users were loaded"), "{}", errors[0]);
        let text = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(text.contains("alice"), "{text}");
        assert!(text.contains("172.16.0.0/12"), "{text}");
        let stored = tuliprox_repository::load_api_user(&app_config).await.expect("load user db");
        let usernames: Vec<&str> =
            stored.iter().flat_map(|target| target.credentials.iter().map(|cred| cred.username.as_str())).collect();
        assert_eq!(usernames, Vec::<&str>::new());
    }

    fn test_app_config_with_proxy(api_proxy_path: &Path) -> tuliprox_core::model::AppConfig {
        use arc_swap::{ArcSwap, ArcSwapAny};
        use std::sync::Arc;
        use tuliprox_core::{
            model::{AppConfig, Config, MediaToolCapabilities, SourcesConfig},
            utils::FileLockManager,
        };

        let paths = ConfigPaths {
            home_path: String::new(),
            config_path: api_proxy_path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            storage_path: String::new(),
            config_file_path: String::new(),
            sources_file_path: String::new(),
            mapping_file_path: None,
            mapping_files_used: None,
            template_file_path: None,
            template_files_used: None,
            failover_file_path: None,
            api_proxy_file_path: api_proxy_path.to_string_lossy().into_owned(),
            custom_stream_response_path: None,
        };
        AppConfig {
            config: Arc::new(ArcSwap::from_pointee(Config {
                backup_dir: api_proxy_path.parent().map(|p| p.join("backup").to_string_lossy().into_owned()),
                ..Config::default()
            })),
            sources: Arc::new(ArcSwap::from_pointee(SourcesConfig::default())),
            hdhomerun: Arc::new(ArcSwapAny::default()),
            plugins: Arc::default(),
            api_proxy: Arc::new(ArcSwapAny::default()),
            paths: Arc::new(ArcSwap::from_pointee(paths)),
            file_locks: Arc::new(FileLockManager::default()),
            custom_stream_response: Arc::new(ArcSwapAny::default()),
            access_token_secret: [0; 32],
            encrypt_secret: [0; 16],
            media_tools: Arc::new(MediaToolCapabilities::new()),
            failover: Arc::default(),
        }
    }

    #[tokio::test]
    async fn legacy_plan_with_invalid_recording_quota_is_not_migrated() {
        let dir = tempdir().expect("temp dir");
        let proxy_path = dir.path().join("api-proxy.yml");
        let plans_path = dir.path().join("plans.yml");
        let legacy_yaml = r"
plans:
  - name: invalid_legacy
    player_features:
      recording_quota: 0
";
        tokio::fs::write(&proxy_path, legacy_yaml).await.expect("write api-proxy.yml");

        let app_config = test_app_config_with_proxy(&proxy_path);
        let mut api_proxy = tuliprox_core::model::ApiProxyConfig::default();

        super::apply_authoritative_plans(&app_config, &mut api_proxy, true).await;

        assert!(!plans_path.exists());
        assert_eq!(api_proxy.plans.len(), 0);

        // A read without env resolution must not migrate invalid plans either.
        super::apply_authoritative_plans(&app_config, &mut api_proxy, false).await;

        assert!(!plans_path.exists());
        assert_eq!(api_proxy.plans.len(), 0);
    }

    #[tokio::test]
    async fn legacy_plan_with_valid_recording_quota_is_migrated() {
        let dir = tempdir().expect("temp dir");
        let proxy_path = dir.path().join("api-proxy.yml");
        let plans_path = dir.path().join("plans.yml");
        let legacy_yaml = r"
plans:
  - name: valid_legacy
    player_features:
      recording_quota: 20GB
";
        tokio::fs::write(&proxy_path, legacy_yaml).await.expect("write api-proxy.yml");

        let app_config = test_app_config_with_proxy(&proxy_path);
        let mut api_proxy = tuliprox_core::model::ApiProxyConfig::default();

        super::apply_authoritative_plans(&app_config, &mut api_proxy, true).await;

        assert!(plans_path.exists());
        let reread = super::read_plans_file(&plans_path.to_string_lossy(), true);
        assert!(reread.is_ok());
        let plans_dto = reread.expect("read plans").expect("plans found");
        assert_eq!(plans_dto.plans.len(), 1);
        assert_eq!(plans_dto.plans[0].name, "valid_legacy");
        assert_eq!(api_proxy.plans.len(), 1);
        assert_eq!(api_proxy.plans[0].name, "valid_legacy");
    }

    #[tokio::test]
    async fn legacy_plan_with_empty_player_features_is_normalized_on_migration() {
        let dir = tempdir().expect("temp dir");
        let proxy_path = dir.path().join("api-proxy.yml");
        let plans_path = dir.path().join("plans.yml");
        let legacy_yaml = r"
plans:
  - name: empty_features_legacy
    player_features: {}
";
        tokio::fs::write(&proxy_path, legacy_yaml).await.expect("write api-proxy.yml");

        let app_config = test_app_config_with_proxy(&proxy_path);
        let mut api_proxy = tuliprox_core::model::ApiProxyConfig::default();

        super::apply_authoritative_plans(&app_config, &mut api_proxy, true).await;

        assert!(plans_path.exists());
        assert_eq!(api_proxy.plans.len(), 1);
        assert_eq!(api_proxy.plans[0].name, "empty_features_legacy");
        assert_eq!(api_proxy.plans[0].player_features, None);

        let reread = super::read_plans_file(&plans_path.to_string_lossy(), true);
        assert!(reread.is_ok());
        let plans_dto = reread.expect("read plans").expect("plans found");
        assert_eq!(plans_dto.plans.len(), 1);
        assert_eq!(plans_dto.plans[0].player_features, None);
    }

    #[tokio::test]
    async fn legacy_plan_trial_yaml_is_read_as_expiry_and_saved_without_trial() {
        let dir = tempdir().expect("temp dir");
        let plans_path = dir.path().join("plans.yml");
        let backup_dir = dir.path().join("backup");
        let legacy_yaml = "plans:\n  - name: legacy_plan\n    trial:\n      duration: 7d\n";
        tokio::fs::write(&plans_path, legacy_yaml).await.expect("write plans.yml");

        let plans_path_str = plans_path.to_string_lossy().to_string();
        let loaded = super::read_plans_file(&plans_path_str, true).expect("read plans").expect("plans found");
        assert_eq!(loaded.plans.len(), 1);
        assert_eq!(loaded.plans[0].expiry.as_deref(), Some("7d"));
        assert_eq!(loaded.plans[0].trial, None);

        super::save_plans(&plans_path_str, &backup_dir.to_string_lossy(), &loaded).await.expect("save plans");
        let saved = tokio::fs::read_to_string(&plans_path).await.expect("read saved plans.yml");
        assert!(saved.contains("expiry: 7d"), "{saved}");
        assert!(!saved.contains("trial"), "{saved}");
    }

    #[tokio::test]
    async fn strict_read_rejects_merged_duplicate_before_migrating_credentials() {
        let dir = tempdir().expect("temp dir");
        let proxy_path = dir.path().join("api-proxy.yml");
        let yaml = "server:\n  - name: default\n    protocol: http\n    host: localhost\n    port: 8901\n    timezone: UTC\n    message: ''\n    path: /\nuser:\n  - target: default\n    credentials:\n      - username: alice\n        password: alicepass\n        subsonic_password: musicpass\n";
        tokio::fs::write(&proxy_path, yaml).await.expect("write api-proxy.yml");
        let sources_path = dir.path().join("source.yml");
        tokio::fs::write(&sources_path, "inputs: []\nsources: []\n").await.expect("write source.yml");

        let app_config = test_app_config_with_proxy(&proxy_path);
        {
            let mut paths = (**app_config.paths.load()).clone();
            paths.sources_file_path = sources_path.to_string_lossy().into_owned();
            app_config.paths.store(std::sync::Arc::new(paths));
        }
        let db_user_dto = shared::model::ProxyUserCredentialsDto {
            username: "mallory".to_string(),
            password: "mallorypass".to_string(),
            subsonic_password: Some("musicpass".to_string()),
            ..Default::default()
        };
        let db_users = vec![tuliprox_core::model::TargetUser {
            target: "default".to_string(),
            credentials: vec![std::sync::Arc::new(tuliprox_core::model::ProxyUserCredentials::from(&db_user_dto))],
        }];
        tuliprox_repository::store_api_user(&app_config, &db_users).await.expect("seed user db");
        let db_path = tuliprox_repository::get_api_user_db_path(&app_config);
        assert!(db_path.exists(), "seeded user db exists");

        let result = super::read_api_proxy_config(&app_config, true).await;

        assert!(result.is_err(), "merged duplicate music password must fail the strict read: {result:?}");
        let after = tokio::fs::read(&proxy_path).await.expect("read api-proxy.yml");
        assert_eq!(after, yaml.as_bytes(), "api-proxy.yml stays untouched when validation fails");
        assert!(db_path.exists(), "user db stays in place when validation fails");
    }

    const ALICE_YAML: &str = "server:\n  - name: default\n    protocol: http\n    host: localhost\n    port: 8901\n    timezone: UTC\n    message: ''\n    path: /\nuser:\n  - target: default\n    credentials:\n      - username: alice\n        password: alicepass\n        subsonic_password: alice-music\n";

    async fn seed_proxy_and_sources(dir: &Path, yaml: &str) -> (std::path::PathBuf, tuliprox_core::model::AppConfig) {
        let proxy_path = dir.join("api-proxy.yml");
        tokio::fs::write(&proxy_path, yaml).await.expect("write api-proxy.yml");
        let sources_path = dir.join("source.yml");
        tokio::fs::write(&sources_path, "inputs: []\nsources: []\n").await.expect("write source.yml");
        let app_config = test_app_config_with_proxy(&proxy_path);
        let mut paths = (**app_config.paths.load()).clone();
        paths.sources_file_path = sources_path.to_string_lossy().into_owned();
        app_config.paths.store(std::sync::Arc::new(paths));
        (proxy_path, app_config)
    }

    fn db_credential(
        username: &str,
        password: &str,
        subsonic_password: &str,
    ) -> tuliprox_core::model::ProxyUserCredentials {
        let dto = shared::model::ProxyUserCredentialsDto {
            username: username.to_string(),
            password: password.to_string(),
            subsonic_password: Some(subsonic_password.to_string()),
            ..Default::default()
        };
        tuliprox_core::model::ProxyUserCredentials::from(&dto)
    }

    #[tokio::test]
    async fn strict_read_fails_when_user_db_is_unreadable() {
        let dir = tempdir().expect("temp dir");
        let (_proxy_path, app_config) = seed_proxy_and_sources(dir.path(), ALICE_YAML).await;
        let db_path = tuliprox_repository::get_api_user_db_path(&app_config);
        tokio::fs::write(&db_path, b"garbage bytes that are not a user database".repeat(64))
            .await
            .expect("write corrupt user db");

        let result = super::read_api_proxy_config(&app_config, true).await;

        assert!(result.is_err(), "strict read must fail on an unreadable user db: {result:?}");
        assert!(db_path.exists(), "unreadable user db stays in place when the strict read fails");
    }

    #[tokio::test]
    async fn startup_read_tolerates_unreadable_user_db() {
        let dir = tempdir().expect("temp dir");
        let (_proxy_path, app_config) = seed_proxy_and_sources(dir.path(), ALICE_YAML).await;
        let db_path = tuliprox_repository::get_api_user_db_path(&app_config);
        tokio::fs::write(&db_path, b"garbage bytes that are not a user database".repeat(64))
            .await
            .expect("write corrupt user db");

        let result = super::read_api_proxy_config_at_startup(&app_config, true).await;

        let api_proxy = result.expect("startup read stays tolerant").expect("api proxy found");
        assert_eq!(api_proxy.user.len(), 1);
        assert_eq!(api_proxy.user[0].credentials.len(), 1);
        assert_eq!(api_proxy.user[0].credentials[0].username, "alice");
        assert_eq!(
            api_proxy.user[0].credentials[0].music_id, None,
            "an incomplete startup list skips the music id migration"
        );
    }

    #[tokio::test]
    async fn startup_read_with_readable_user_db_assigns_music_ids() {
        let dir = tempdir().expect("temp dir");
        let (_proxy_path, app_config) = seed_proxy_and_sources(dir.path(), ALICE_YAML).await;
        let db_users = vec![tuliprox_core::model::TargetUser {
            target: "default".to_string(),
            credentials: vec![std::sync::Arc::new(db_credential("mallory", "mallorypass", "mallory-music"))],
        }];
        tuliprox_repository::store_api_user(&app_config, &db_users).await.expect("seed user db");

        let result = super::read_api_proxy_config_at_startup(&app_config, true).await;

        let api_proxy = result.expect("startup read").expect("api proxy found");
        let usernames: Vec<String> = api_proxy
            .user
            .iter()
            .flat_map(|target| target.credentials.iter().map(|cred| cred.username.clone()))
            .collect();
        assert_eq!(usernames, vec!["alice".to_string(), "mallory".to_string()]);
        let music_ids: Vec<String> = api_proxy
            .user
            .iter()
            .flat_map(|target| target.credentials.iter())
            .map(|cred| cred.music_id.clone().expect("a complete startup list assigns music ids"))
            .collect();
        assert_eq!(music_ids.len(), 2);
        assert!(music_ids.iter().all(|id| id.len() == 32), "generated ids are 128 bit hex: {music_ids:?}");
        assert_ne!(music_ids[0], music_ids[1], "each account gets its own id");
    }

    fn db_credential_with_music_id(
        username: &str,
        password: &str,
        music_id: &str,
    ) -> tuliprox_core::model::ProxyUserCredentials {
        let dto = shared::model::ProxyUserCredentialsDto {
            username: username.to_string(),
            password: password.to_string(),
            subsonic_password: Some("alice-music".to_string()),
            music_id: Some(music_id.to_string()),
            ..Default::default()
        };
        tuliprox_core::model::ProxyUserCredentials::from(&dto)
    }

    #[tokio::test]
    async fn startup_yaml_to_db_merge_keeps_the_stored_music_id() {
        let dir = tempdir().expect("temp dir");
        let yaml = "server:\n  - name: default\n    protocol: http\n    host: localhost\n    port: 8901\n    timezone: UTC\n    message: ''\n    path: /\nuse_user_db: true\nuser:\n  - target: default\n    credentials:\n      - username: alice\n        password: alicepass\n        subsonic_password: alice-music\n";
        let (_proxy_path, app_config) = seed_proxy_and_sources(dir.path(), yaml).await;
        let db_users = vec![tuliprox_core::model::TargetUser {
            target: "default".to_string(),
            credentials: vec![std::sync::Arc::new(db_credential_with_music_id("alice", "dbpass", "db-alice-id"))],
        }];
        tuliprox_repository::store_api_user(&app_config, &db_users).await.expect("seed user db");

        let api_proxy = super::read_api_proxy_config_at_startup(&app_config, true)
            .await
            .expect("startup read")
            .expect("api proxy found");
        assert_eq!(
            api_proxy.user[0].credentials[0].music_id.as_deref(),
            Some("db-alice-id"),
            "the merged account keeps the id stored in the user db"
        );
        let stored = tuliprox_repository::load_api_user(&app_config).await.expect("user db loads");
        let stored_alice = stored
            .iter()
            .flat_map(|target| target.credentials.iter())
            .find(|cred| cred.username == "alice")
            .expect("alice in db");
        assert_eq!(
            stored_alice.music_id.as_deref(),
            Some("db-alice-id"),
            "the yaml row without an id must not overwrite the stored id"
        );
    }

    fn target_user_with_credential(
        target: &str,
        username: &str,
        subsonic_password: &str,
        music_id: Option<&str>,
    ) -> tuliprox_core::model::TargetUser {
        let dto = shared::model::ProxyUserCredentialsDto {
            username: username.to_string(),
            password: "pass".to_string(),
            subsonic_password: Some(subsonic_password.to_string()),
            music_id: music_id.map(str::to_string),
            ..Default::default()
        };
        tuliprox_core::model::TargetUser {
            target: target.to_string(),
            credentials: vec![std::sync::Arc::new(tuliprox_core::model::ProxyUserCredentials::from(&dto))],
        }
    }

    #[test]
    fn merged_candidate_in_db_mode_keeps_the_stored_id_by_username_across_targets() {
        let users = vec![target_user_with_credential("target-b", "alice", "alice-music", None)];
        let stored = vec![target_user_with_credential("target-a", "alice", "alice-music", Some("stored-id-x"))];
        let candidate = super::merged_user_candidate(&users, &stored, true);
        let alice = candidate
            .iter()
            .flat_map(|target| target.credentials.iter())
            .find(|cred| cred.username == "alice")
            .expect("alice in candidate");
        assert_eq!(
            alice.music_id.as_deref(),
            Some("stored-id-x"),
            "db mode keeps the stored id by username even when the target moved"
        );
    }

    #[test]
    fn merged_candidate_in_file_mode_keeps_the_stored_id_per_target() {
        let users = vec![target_user_with_credential("target-b", "alice", "alice-music", None)];
        let stored = vec![target_user_with_credential("target-a", "alice", "alice-music", Some("stored-id-x"))];
        let candidate = super::merged_user_candidate(&users, &stored, false);
        let in_a = candidate
            .iter()
            .find(|target| target.target == "target-a")
            .expect("stored target-a block remains")
            .credentials[0]
            .clone();
        assert_eq!(in_a.music_id.as_deref(), Some("stored-id-x"), "the target-a row keeps its id");
        let in_b = candidate
            .iter()
            .find(|target| target.target == "target-b")
            .expect("yaml target-b block remains")
            .credentials[0]
            .clone();
        assert_eq!(in_b.music_id, None, "file mode does not carry the id across targets");
    }

    #[tokio::test]
    async fn startup_persists_music_ids_across_blocks_with_the_same_target() {
        let dir = tempdir().expect("temp dir");
        let yaml = "server:\n  - name: default\n    protocol: http\n    host: localhost\n    port: 8901\n    timezone: UTC\n    message: ''\n    path: /\nuser:\n  - target: default\n    credentials:\n      - username: alice\n        password: alicepass\n        subsonic_password: alice-music\n  - target: default\n    credentials:\n      - username: bob\n        password: bobpass\n        subsonic_password: bob-music\n";
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), yaml).await;

        let api_proxy = super::read_api_proxy_config_at_startup(&app_config, true)
            .await
            .expect("startup read")
            .expect("api proxy found");
        let mut published: Vec<(String, String)> = api_proxy
            .user
            .iter()
            .flat_map(|target| target.credentials.iter())
            .map(|cred| (cred.username.clone(), cred.music_id.clone().unwrap_or_default()))
            .collect();
        published.sort();
        assert_eq!(published.len(), 2, "both accounts publish");
        let alice_id = published[0].1.clone();
        let bob_id = published[1].1.clone();
        assert_eq!(published[0].0, "alice");
        assert_eq!(published[1].0, "bob");
        assert_eq!(alice_id.len(), 32, "alice gets an id: {published:?}");
        assert_eq!(bob_id.len(), 32, "bob in the second block gets an id: {published:?}");
        assert_ne!(alice_id, bob_id, "each account gets its own id");
        let yaml_after = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(yaml_after.contains(&alice_id), "alice id persists to the file: {yaml_after}");
        assert!(yaml_after.contains(&bob_id), "bob id persists to the file: {yaml_after}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn text_write_over_owner_only_file_keeps_owner_only_mode() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir()?;
        let path = dir.path().join("api-proxy.yml");
        tokio::fs::write(&path, "old content").await?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;

        let written = write_config_text_file(
            path.to_string_lossy().as_ref(),
            dir.path().join("backup").to_string_lossy().as_ref(),
            "new content",
            "api-proxy.yml",
            None,
        )
        .await?;

        assert!(written);
        assert_eq!(tokio::fs::read_to_string(&path).await?, "new content");
        let mode = std::fs::metadata(&path)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "the replaced file stays owner-only");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn text_write_keeps_existing_mode_and_creates_new_files_owner_only() -> Result<(), Box<dyn std::error::Error>>
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir()?;
        let backup = dir.path().join("backup");
        let shared = dir.path().join("config.yml");
        tokio::fs::write(&shared, "old content").await?;
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o640))?;
        write_config_text_file(
            shared.to_string_lossy().as_ref(),
            backup.to_string_lossy().as_ref(),
            "new content",
            "config.yml",
            None,
        )
        .await?;
        assert_eq!(std::fs::metadata(&shared)?.permissions().mode() & 0o777, 0o640, "existing mode is kept");

        let fresh = dir.path().join("plans.yml");
        write_config_text_file(
            fresh.to_string_lossy().as_ref(),
            backup.to_string_lossy().as_ref(),
            "plans: []",
            "plans.yml",
            None,
        )
        .await?;
        assert_eq!(std::fs::metadata(&fresh)?.permissions().mode() & 0o777, 0o600, "a new file is owner-only");
        Ok(())
    }

    #[tokio::test]
    async fn startup_db_to_yaml_merge_keeps_the_stored_music_id() {
        let dir = tempdir().expect("temp dir");
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), ALICE_YAML).await;
        let db_users = vec![tuliprox_core::model::TargetUser {
            target: "default".to_string(),
            credentials: vec![std::sync::Arc::new(db_credential_with_music_id("alice", "dbpass", "db-alice-id"))],
        }];
        tuliprox_repository::store_api_user(&app_config, &db_users).await.expect("seed user db");

        let api_proxy = super::read_api_proxy_config_at_startup(&app_config, true)
            .await
            .expect("startup read")
            .expect("api proxy found");
        assert_eq!(
            api_proxy.user[0].credentials[0].music_id.as_deref(),
            Some("db-alice-id"),
            "the merged account keeps the id stored in the user db"
        );
        let yaml_after = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(yaml_after.contains("db-alice-id"), "the stored id reaches the yaml file: {yaml_after}");
    }

    fn state_file_path(storage: &Path, key: &str) -> std::path::PathBuf {
        let stem = tuliprox_core::model::music_state_stem(key);
        storage.join("subsonic").join("users").join(format!("{stem}.json"))
    }

    fn set_storage_path(app_config: &tuliprox_core::model::AppConfig, storage: &Path) {
        let mut paths = (**app_config.paths.load()).clone();
        paths.storage_path = storage.to_string_lossy().into_owned();
        app_config.paths.store(std::sync::Arc::new(paths));
    }

    #[tokio::test]
    async fn startup_migration_persists_yaml_id_and_leaves_username_keyed_file() {
        let dir = tempdir().expect("temp dir");
        let storage = dir.path().join("storage");
        let username_file = state_file_path(&storage, "alice");
        std::fs::create_dir_all(username_file.parent().expect("users dir")).expect("users dir");
        std::fs::write(&username_file, b"{\"starred\":{}}").expect("username-keyed state file");
        let mut sidecar_name = username_file.clone().into_os_string();
        sidecar_name.push(".corrupt-1");
        let username_sidecar = std::path::PathBuf::from(sidecar_name);
        std::fs::write(&username_sidecar, "evidence").expect("username-keyed sidecar");

        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), ALICE_YAML).await;
        set_storage_path(&app_config, &storage);

        let api_proxy = super::read_api_proxy_config_at_startup(&app_config, true)
            .await
            .expect("startup read")
            .expect("api proxy found");
        let alice = &api_proxy.user[0].credentials[0];
        let music_id = alice.music_id.clone().expect("startup migration assigns the id");
        assert_eq!(music_id.len(), 32);

        let yaml_after = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(yaml_after.contains(&music_id), "the id is persisted to api-proxy.yml: {yaml_after}");
        assert_eq!(
            std::fs::read(&username_file).expect("username-keyed file stays"),
            b"{\"starred\":{}}",
            "the username-keyed file is not moved"
        );
        assert_eq!(std::fs::read(&username_sidecar).expect("sidecar stays"), b"evidence");
        assert!(
            !state_file_path(&storage, &format!("music:{music_id}")).exists(),
            "no id-keyed file appears from the migration"
        );
    }

    #[tokio::test]
    async fn startup_migration_persists_db_id_and_leaves_username_keyed_file() {
        let dir = tempdir().expect("temp dir");
        let storage = dir.path().join("storage");
        let username_file = state_file_path(&storage, "bob");
        std::fs::create_dir_all(username_file.parent().expect("users dir")).expect("users dir");
        std::fs::write(&username_file, b"{}").expect("username-keyed state file");

        let yaml = "server:\n  - name: default\n    protocol: http\n    host: localhost\n    port: 8901\n    timezone: UTC\n    message: ''\n    path: /\nuse_user_db: true\n";
        let (_proxy_path, app_config) = seed_proxy_and_sources(dir.path(), yaml).await;
        set_storage_path(&app_config, &storage);
        let db_users = vec![tuliprox_core::model::TargetUser {
            target: "default".to_string(),
            credentials: vec![std::sync::Arc::new(db_credential("bob", "bobpass", "bob-music"))],
        }];
        tuliprox_repository::store_api_user(&app_config, &db_users).await.expect("seed user db");

        let api_proxy = super::read_api_proxy_config_at_startup(&app_config, true)
            .await
            .expect("startup read")
            .expect("api proxy found");
        let bob = &api_proxy.user[0].credentials[0];
        assert_eq!(bob.username, "bob");
        let music_id = bob.music_id.clone().expect("startup migration assigns the id");

        let stored = tuliprox_repository::load_api_user(&app_config).await.expect("user db loads");
        let stored_bob = stored
            .iter()
            .flat_map(|target| target.credentials.iter())
            .find(|cred| cred.username == "bob")
            .expect("bob in db");
        assert_eq!(stored_bob.music_id.as_deref(), Some(music_id.as_str()), "the id is persisted to the user db");
        assert_eq!(stored_bob.password, "bobpass", "only the music id was filled in");
        assert!(username_file.exists(), "the username-keyed file is not moved");
        assert!(
            !state_file_path(&storage, &format!("music:{music_id}")).exists(),
            "no id-keyed file appears from the migration"
        );
    }

    #[tokio::test]
    async fn startup_migration_persist_failure_leaves_the_account_without_id() {
        let dir = tempdir().expect("temp dir");
        let storage = dir.path().join("storage");
        let username_file = state_file_path(&storage, "alice");
        std::fs::create_dir_all(username_file.parent().expect("users dir")).expect("users dir");
        std::fs::write(&username_file, b"{}").expect("username-keyed state file");

        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), ALICE_YAML).await;
        set_storage_path(&app_config, &storage);
        // A regular file where the backup directory would be created
        // makes every config save fail.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"blocked").expect("blocking file");
        {
            let mut config = (**app_config.config.load()).clone();
            config.backup_dir = Some(blocker.join("backup").to_string_lossy().into_owned());
            app_config.config.store(std::sync::Arc::new(config));
        }

        let api_proxy = super::read_api_proxy_config_at_startup(&app_config, true)
            .await
            .expect("startup read stays tolerant")
            .expect("api proxy found");
        assert_eq!(
            api_proxy.user[0].credentials[0].music_id, None,
            "a persist failure leaves the account without a music id for this run"
        );
        assert!(username_file.exists(), "the username-keyed file stays in place after a persist failure");
        let yaml_after = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(!yaml_after.contains("music_id"), "no id reached the file: {yaml_after}");
    }

    const HAND_FORMATTED_YAML: &str = "# my users\nuser:\n  - target: 'default'\n    credentials:\n      # the boss\n      - password: \"alicepass\"\n        username: alice\n        music_id: \"0123456789abcdef0123456789abcdef\"\n\nserver:\n    - {name: default, protocol: http, host: localhost, port: 8901, timezone: UTC, message: '', path: /}\n";

    #[tokio::test]
    async fn hand_formatted_api_proxy_is_not_rewritten_on_load() {
        let dir = tempdir().expect("temp dir");
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), HAND_FORMATTED_YAML).await;

        for _ in 0..2 {
            super::read_api_proxy_config_at_startup(&app_config, true).await.expect("startup read").expect("found");
            super::read_api_proxy_config(&app_config, true).await.expect("reload").expect("found");
        }

        let after = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert_eq!(after, HAND_FORMATTED_YAML);
    }

    #[tokio::test]
    async fn env_reference_in_api_proxy_survives_a_load() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_PROXY_LOAD_PASS_41C7", "resolved-secret");
        let yaml = HAND_FORMATTED_YAML.replace("alicepass", "${env:TULIPROX_TEST_PROXY_LOAD_PASS_41C7}");
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;

        let api_proxy = super::read_api_proxy_config(&app_config, true).await.expect("reload").expect("found");

        assert_eq!(api_proxy.user[0].credentials[0].password, "resolved-secret");
        let after = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert_eq!(after, yaml);
    }

    #[tokio::test]
    async fn users_moved_to_the_db_keep_env_references_in_the_file() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_PROXY_HOST_41C7", "resolved.example");
        let yaml = format!(
            "use_user_db: true\n{}",
            HAND_FORMATTED_YAML.replace("host: localhost", "host: \"${env:TULIPROX_TEST_PROXY_HOST_41C7}\"")
        );
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;

        let api_proxy = super::read_api_proxy_config(&app_config, true).await.expect("reload").expect("found");

        assert_eq!(api_proxy.server[0].host, "resolved.example");
        assert_eq!(api_proxy.user[0].credentials[0].username, "alice");
        let raw = super::read_api_proxy_file(&proxy_path.to_string_lossy(), false).expect("raw read").expect("found");
        assert_eq!(raw.server[0].host, "${env:TULIPROX_TEST_PROXY_HOST_41C7}");
        assert!(raw.user.is_empty(), "the users live in the db now: {:?}", raw.user);
    }

    #[tokio::test]
    async fn an_empty_env_music_id_is_replaced_by_the_stored_one() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_MUSIC_ID_41C7", "");
        let yaml = format!("{ALICE_YAML}        music_id: \"${{env:TULIPROX_TEST_MUSIC_ID_41C7}}\"\n");
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        let db_users = vec![tuliprox_core::model::TargetUser {
            target: "default".to_string(),
            credentials: vec![std::sync::Arc::new(db_credential_with_music_id("alice", "alicepass", "db-alice-id"))],
        }];
        tuliprox_repository::store_api_user(&app_config, &db_users).await.expect("seed user db");

        super::read_api_proxy_config(&app_config, true).await.expect("reload").expect("found");

        let raw = super::read_api_proxy_file(&proxy_path.to_string_lossy(), false).expect("raw read").expect("found");
        assert_eq!(raw.user[0].credentials[0].music_id.as_deref(), Some("db-alice-id"));
        assert!(!tuliprox_repository::get_api_user_db_path(&app_config).exists());
    }

    #[tokio::test]
    async fn a_user_replaced_in_the_file_after_the_read_is_not_removed() {
        let dir = tempdir().expect("temp dir");
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), ALICE_YAML).await;
        let mut api_proxy = super::read_api_proxy_config(&app_config, true).await.expect("read").expect("found");
        let edited = ALICE_YAML.replace("alice", "bob");
        tokio::fs::write(&proxy_path, &edited).await.expect("edit api-proxy.yml");

        api_proxy.use_user_db = true;
        let mut errors = Vec::new();
        super::migrate_api_user(&mut api_proxy, &app_config, &mut errors).await;

        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml"), edited);
    }

    #[tokio::test]
    async fn users_moved_to_the_file_keep_existing_entries_as_written() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_PROXY_USER_41C7", "alice");
        std::env::set_var("TULIPROX_TEST_PROXY_PASS_41C7", "resolved-secret");
        let yaml = ALICE_YAML
            .replace("username: alice", "username: ${env:TULIPROX_TEST_PROXY_USER_41C7}")
            .replace("alicepass", "${env:TULIPROX_TEST_PROXY_PASS_41C7}");
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        let db_users = vec![
            tuliprox_core::model::TargetUser {
                target: "default".to_string(),
                credentials: vec![
                    std::sync::Arc::new(db_credential_with_music_id("alice", "dbpass", "db-alice-id")),
                    std::sync::Arc::new(db_credential("bob", "bobpass", "bob-music")),
                ],
            },
            tuliprox_core::model::TargetUser {
                target: "other".to_string(),
                credentials: vec![std::sync::Arc::new(db_credential("carol", "carolpass", "carol-music"))],
            },
        ];
        tuliprox_repository::store_api_user(&app_config, &db_users).await.expect("seed user db");
        let db_path = tuliprox_repository::get_api_user_db_path(&app_config);

        super::read_api_proxy_config(&app_config, true).await.expect("reload").expect("found");

        let raw = super::read_api_proxy_file(&proxy_path.to_string_lossy(), false).expect("raw read").expect("found");
        let written: Vec<(&str, &str, &str, Option<&str>)> = raw
            .user
            .iter()
            .flat_map(|target| {
                target.credentials.iter().map(|cred| {
                    (target.target.as_str(), cred.username.as_str(), cred.password.as_str(), cred.music_id.as_deref())
                })
            })
            .collect();
        assert_eq!(
            written,
            vec![
                (
                    "default",
                    "${env:TULIPROX_TEST_PROXY_USER_41C7}",
                    "${env:TULIPROX_TEST_PROXY_PASS_41C7}",
                    Some("db-alice-id")
                ),
                ("default", "bob", "bobpass", None),
                ("other", "carol", "carolpass", None),
            ]
        );
        assert!(!db_path.exists(), "the db is gone once the file holds its users");

        let first = tokio::fs::read(&proxy_path).await.expect("api-proxy.yml");
        super::read_api_proxy_config(&app_config, true).await.expect("second reload").expect("found");
        assert_eq!(tokio::fs::read(&proxy_path).await.expect("api-proxy.yml"), first);
    }

    #[tokio::test]
    async fn disabled_auto_write_keeps_the_files_and_migrates_in_memory() {
        let dir = tempdir().expect("temp dir");
        let yaml = format!("use_user_db: true\nplans:\n  - name: gold\n    max_connections: 3\n{ALICE_YAML}");
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        disable_auto_write(&app_config);

        let api_proxy =
            super::read_api_proxy_config_at_startup(&app_config, true).await.expect("startup read").expect("found");

        assert_eq!(api_proxy.user[0].credentials[0].username, "alice");
        assert_eq!(api_proxy.plans.iter().map(|plan| plan.name.as_str()).collect::<Vec<_>>(), vec!["gold"]);
        assert_eq!(tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml"), yaml);
        assert!(!dir.path().join("plans.yml").exists());
        assert!(!tuliprox_repository::get_api_user_db_path(&app_config).exists());
    }

    #[tokio::test]
    async fn disabled_auto_write_keeps_the_user_db_and_assigns_no_music_id() {
        let dir = tempdir().expect("temp dir");
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), ALICE_YAML).await;
        disable_auto_write(&app_config);
        let db_users = vec![tuliprox_core::model::TargetUser {
            target: "default".to_string(),
            credentials: vec![std::sync::Arc::new(db_credential("bob", "bobpass", "bob-music"))],
        }];
        tuliprox_repository::store_api_user(&app_config, &db_users).await.expect("seed user db");

        let api_proxy =
            super::read_api_proxy_config_at_startup(&app_config, true).await.expect("startup read").expect("found");

        let users: Vec<(&str, Option<&str>)> = api_proxy.user[0]
            .credentials
            .iter()
            .map(|cred| (cred.username.as_str(), cred.music_id.as_deref()))
            .collect();
        assert_eq!(users, vec![("alice", None), ("bob", None)]);
        assert_eq!(tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml"), ALICE_YAML);
        assert!(tuliprox_repository::get_api_user_db_path(&app_config).exists());
    }

    fn user_names(users: &[tuliprox_core::model::TargetUser]) -> Vec<&str> {
        users.iter().flat_map(|target| &target.credentials).map(|user| user.username.as_str()).collect()
    }

    fn accounts_of(users: &[tuliprox_core::model::TargetUser]) -> Vec<(String, String, String)> {
        users
            .iter()
            .flat_map(|target| {
                target
                    .credentials
                    .iter()
                    .map(|cred| (target.target.clone(), cred.username.clone(), cred.password.clone()))
            })
            .collect()
    }

    async fn loaded_api_proxy(app_config: &tuliprox_core::model::AppConfig) -> tuliprox_core::model::ApiProxyConfig {
        let api_proxy = super::read_api_proxy_config(app_config, true).await.expect("load").expect("found");
        app_config.set_api_proxy(api_proxy.clone()).expect("publish");
        api_proxy
    }

    #[tokio::test]
    async fn saving_users_keeps_plans_that_are_still_in_the_api_proxy_file() {
        for use_user_db in [true, false] {
            let dir = tempdir().expect("temp dir");
            let yaml =
                format!("use_user_db: {use_user_db}\nplans:\n  - name: gold\n    max_connections: 3\n{ALICE_YAML}");
            let (_, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
            disable_auto_write(&app_config);
            let mut api_proxy = super::read_api_proxy_config(&app_config, true).await.expect("load").expect("found");
            app_config.set_api_proxy(api_proxy.clone()).expect("publish");
            assert!(!dir.path().join("plans.yml").exists());

            api_proxy.user.clear();
            super::save_api_users(&app_config, &api_proxy).await.expect("save");

            let loaded = super::read_api_proxy_config(&app_config, true).await.expect("reload").expect("found");
            assert_eq!(loaded.plans.iter().map(|plan| plan.name.as_str()).collect::<Vec<_>>(), ["gold"]);
            assert!(user_names(&loaded.user).is_empty(), "use_user_db={use_user_db}");
        }
    }

    #[tokio::test]
    async fn saving_a_new_user_keeps_the_env_reference_of_another_user() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_SAVE_CREATE_PW", "create-secret-value");
        let yaml = ALICE_YAML.replace("alicepass", "${env:TULIPROX_TEST_SAVE_CREATE_PW}");
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        disable_auto_write(&app_config);
        let mut api_proxy = loaded_api_proxy(&app_config).await;
        api_proxy.user[0].credentials.push(std::sync::Arc::new(db_credential("bob", "bobpass", "bob-music")));

        super::save_api_users(&app_config, &api_proxy).await.expect("save");

        let text = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(text.contains("${env:TULIPROX_TEST_SAVE_CREATE_PW}"), "env reference lost: {text}");
        assert!(!text.contains("create-secret-value"), "secret written to the file: {text}");
        let loaded = super::read_api_proxy_config(&app_config, true).await.expect("reload").expect("found");
        assert_eq!(
            accounts_of(&loaded.user),
            vec![
                ("default".to_string(), "alice".to_string(), "create-secret-value".to_string()),
                ("default".to_string(), "bob".to_string(), "bobpass".to_string()),
            ]
        );
        std::env::remove_var("TULIPROX_TEST_SAVE_CREATE_PW");
    }

    #[tokio::test]
    async fn saving_another_field_keeps_the_env_reference_of_the_password() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_SAVE_UPDATE_PW", "update-secret-value");
        let yaml = ALICE_YAML.replace("alicepass", "${env:TULIPROX_TEST_SAVE_UPDATE_PW}");
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        disable_auto_write(&app_config);
        let mut api_proxy = loaded_api_proxy(&app_config).await;
        std::sync::Arc::make_mut(&mut api_proxy.user[0].credentials[0]).comment = Some("a note".to_string());

        super::save_api_users(&app_config, &api_proxy).await.expect("save");

        let text = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(text.contains("${env:TULIPROX_TEST_SAVE_UPDATE_PW}"), "env reference lost: {text}");
        assert!(text.contains("a note"), "change not written: {text}");
        let loaded = super::read_api_proxy_config(&app_config, true).await.expect("reload").expect("found");
        assert_eq!(
            accounts_of(&loaded.user),
            vec![("default".to_string(), "alice".to_string(), "update-secret-value".to_string())]
        );
        assert_eq!(loaded.user[0].credentials[0].comment.as_deref(), Some("a note"));
        std::env::remove_var("TULIPROX_TEST_SAVE_UPDATE_PW");
    }

    #[tokio::test]
    async fn changing_the_referenced_password_writes_the_new_value() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_SAVE_CHANGE_PW", "change-old-secret");
        let yaml = ALICE_YAML.replace("alicepass", "${env:TULIPROX_TEST_SAVE_CHANGE_PW}");
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        disable_auto_write(&app_config);
        let mut api_proxy = loaded_api_proxy(&app_config).await;
        std::sync::Arc::make_mut(&mut api_proxy.user[0].credentials[0]).password = "brand-new-pass".to_string();

        super::save_api_users(&app_config, &api_proxy).await.expect("save");

        let text = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(text.contains("brand-new-pass"), "new password not written: {text}");
        assert!(!text.contains("${env:TULIPROX_TEST_SAVE_CHANGE_PW}"), "old reference kept: {text}");
        assert!(!text.contains("change-old-secret"), "old secret written to the file: {text}");
        let loaded = super::read_api_proxy_config(&app_config, true).await.expect("reload").expect("found");
        assert_eq!(
            accounts_of(&loaded.user),
            vec![("default".to_string(), "alice".to_string(), "brand-new-pass".to_string())]
        );
        std::env::remove_var("TULIPROX_TEST_SAVE_CHANGE_PW");
    }

    #[tokio::test]
    async fn moving_a_user_to_another_target_keeps_the_env_reference() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_SAVE_MOVE_PW", "move-secret-value");
        let yaml = "server:\n  - name: default\n    protocol: http\n    host: localhost\n    port: 8901\n    timezone: UTC\n    message: ''\n    path: /\nuser:\n  - target: default\n    credentials:\n      - username: alice\n        password: \"${env:TULIPROX_TEST_SAVE_MOVE_PW}\"\n        subsonic_password: alice-music\n  - target: other\n    credentials:\n      - username: bob\n        password: bobpass\n        subsonic_password: bob-music\n";
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), yaml).await;
        disable_auto_write(&app_config);
        let mut api_proxy = loaded_api_proxy(&app_config).await;
        let alice = api_proxy.user[0].credentials.remove(0);
        api_proxy.user[1].credentials.push(alice);

        super::save_api_users(&app_config, &api_proxy).await.expect("save");

        let text = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(text.contains("${env:TULIPROX_TEST_SAVE_MOVE_PW}"), "env reference lost: {text}");
        assert!(!text.contains("move-secret-value"), "secret written to the file: {text}");
        let loaded = super::read_api_proxy_config(&app_config, true).await.expect("reload").expect("found");
        assert_eq!(
            accounts_of(&loaded.user),
            vec![
                ("other".to_string(), "bob".to_string(), "bobpass".to_string()),
                ("other".to_string(), "alice".to_string(), "move-secret-value".to_string()),
            ]
        );
        std::env::remove_var("TULIPROX_TEST_SAVE_MOVE_PW");
    }

    #[tokio::test]
    async fn saving_users_keeps_every_block_of_a_target_that_is_listed_twice() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_SAVE_TWICE_PW", "twice-secret-value");
        let yaml = format!(
            "{ALICE_YAML}  - target: default\n    credentials:\n      - username: bob\n        password: \"${{env:TULIPROX_TEST_SAVE_TWICE_PW}}\"\n        subsonic_password: bob-music\n"
        );
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        disable_auto_write(&app_config);
        let api_proxy = loaded_api_proxy(&app_config).await;

        super::save_api_users(&app_config, &api_proxy).await.expect("save");

        let text = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(text.contains("${env:TULIPROX_TEST_SAVE_TWICE_PW}"), "env reference lost: {text}");
        let loaded = super::read_api_proxy_config(&app_config, true).await.expect("reload").expect("found");
        assert_eq!(
            accounts_of(&loaded.user),
            vec![
                ("default".to_string(), "alice".to_string(), "alicepass".to_string()),
                ("default".to_string(), "bob".to_string(), "twice-secret-value".to_string()),
            ]
        );
        std::env::remove_var("TULIPROX_TEST_SAVE_TWICE_PW");
    }

    #[tokio::test]
    async fn an_env_reference_for_a_number_survives_a_save() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_SAVE_NUMBER", "7");
        let yaml = format!("{ALICE_YAML}        max_connections: ${{env:TULIPROX_TEST_SAVE_NUMBER}}\n");
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        disable_auto_write(&app_config);
        let mut api_proxy = loaded_api_proxy(&app_config).await;
        std::sync::Arc::make_mut(&mut api_proxy.user[0].credentials[0]).comment = Some("a note".to_string());

        super::save_api_users(&app_config, &api_proxy).await.expect("save");

        let text = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(text.contains("${env:TULIPROX_TEST_SAVE_NUMBER}"), "env reference lost: {text}");
        let loaded = super::read_api_proxy_config(&app_config, true).await.expect("reload").expect("found");
        assert_eq!(loaded.user[0].credentials[0].max_connections, 7);
        assert_eq!(loaded.user[0].credentials[0].comment.as_deref(), Some("a note"));
        std::env::remove_var("TULIPROX_TEST_SAVE_NUMBER");
    }

    #[tokio::test]
    async fn env_references_keep_their_quotes() {
        for (index, (written, secret)) in [
            ("\"${env:VAR}\"", "secret #suffix"),
            ("\"a\\\"b ${env:VAR}\"", "secret: suffix"),
            ("'${env:VAR}'", "sec\"ret # \\ [x]"),
            ("'it''s ${env:VAR}' # note", "x: y"),
            ("${env:VAR}", "\"quoted # by the variable\""),
            ("rock '90s ${env:VAR} '70s", "a"),
            ("|-\n          \"k: ${env:VAR}\"", "secret #1"),
            ("\"first\n          ${env:VAR}\"", "secret #1"),
        ]
        .into_iter()
        .enumerate()
        {
            let dir = tempdir().expect("temp dir");
            let name = format!("TULIPROX_TEST_SAVE_QUOTES_{index}");
            std::env::set_var(&name, secret);
            let written = written.replace("VAR", &name);
            let yaml = ALICE_YAML.replace("alicepass", &written);
            assert!(yaml.contains(&written));
            let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
            disable_auto_write(&app_config);
            let mut api_proxy = loaded_api_proxy(&app_config).await;
            let before = api_proxy.user[0].credentials[0].password.clone();
            std::sync::Arc::make_mut(&mut api_proxy.user[0].credentials[0]).comment = Some("a note".to_string());

            super::save_api_users(&app_config, &api_proxy).await.expect("save");

            let text = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
            assert!(text.contains(&format!("${{env:{name}}}")), "{written}: {text}");
            assert!(!text.contains(secret) || secret == "a", "{written}: {text}");
            if !written.contains('\n') {
                assert!(text.contains(written.trim_end_matches(" # note")), "{written}: {text}");
            }
            assert!(!text.contains("tuliprox-env-scalar"), "{text}");
            assert!(!text.contains(super::ENV_SCALAR_MARK), "{text}");
            let loaded = super::read_api_proxy_config(&app_config, true).await.expect("reload").expect("found");
            assert_eq!(loaded.user[0].credentials[0].password, before, "{written}");
            assert_eq!(loaded.user[0].credentials[0].comment.as_deref(), Some("a note"));
            std::env::remove_var(&name);
        }
    }

    #[tokio::test]
    async fn a_block_scalar_reference_with_both_quotes_survives_save() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_SAVE_NO_STYLE", "a\"b'c #1");
        let yaml = ALICE_YAML.replace("alicepass", "|-\n          ${env:TULIPROX_TEST_SAVE_NO_STYLE}");
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        disable_auto_write(&app_config);
        let mut api_proxy = loaded_api_proxy(&app_config).await;
        std::sync::Arc::make_mut(&mut api_proxy.user[0].credentials[0]).comment = Some("a note".to_string());

        super::save_api_users(&app_config, &api_proxy).await.expect("block style fits");

        let text = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(text.contains("${env:TULIPROX_TEST_SAVE_NO_STYLE}"), "{text}");
        assert!(!text.contains("b'c #1"), "{text}");
        let loaded = super::read_api_proxy_config(&app_config, true).await.expect("reload").expect("found");
        assert_eq!(loaded.user[0].credentials[0].password, "a\"b'c #1");
        assert_eq!(loaded.user[0].credentials[0].comment.as_deref(), Some("a note"));
        std::env::remove_var("TULIPROX_TEST_SAVE_NO_STYLE");
    }

    #[tokio::test]
    async fn replacing_a_block_scalar_env_password_saves() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_SAVE_BLOCKED_NEW", "a\"b'c #1");
        let yaml = ALICE_YAML.replace("alicepass", "|-\n          ${env:TULIPROX_TEST_SAVE_BLOCKED_NEW}");
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        disable_auto_write(&app_config);
        let live = loaded_api_proxy(&app_config).await;
        let mut wanted = shared::model::ApiProxyConfigDto::from(&live);
        wanted.user[0].credentials[0].password = "newpass".to_string();

        super::save_api_proxy_preserving_env(&proxy_path.to_string_lossy(), &dir.path().to_string_lossy(), &wanted)
            .await
            .expect("replacing the password must save");

        let text = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(text.contains("newpass"), "{text}");
        assert!(!text.contains("TULIPROX_TEST_SAVE_BLOCKED_NEW"), "{text}");
        std::env::remove_var("TULIPROX_TEST_SAVE_BLOCKED_NEW");
    }

    #[tokio::test]
    async fn deleting_an_account_with_a_block_scalar_env_password_saves() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_SAVE_BLOCKED_DEL", "a\"b'c #1");
        let yaml = ALICE_YAML.replace("alicepass", "|-\n          ${env:TULIPROX_TEST_SAVE_BLOCKED_DEL}");
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        disable_auto_write(&app_config);
        let live = loaded_api_proxy(&app_config).await;
        let mut wanted = shared::model::ApiProxyConfigDto::from(&live);
        wanted.user[0].credentials.clear();

        super::save_api_proxy_preserving_env(&proxy_path.to_string_lossy(), &dir.path().to_string_lossy(), &wanted)
            .await
            .expect("deleting the account must save");

        let text = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(!text.contains("TULIPROX_TEST_SAVE_BLOCKED_DEL"), "{text}");
        assert!(!text.contains("alice"), "{text}");
        std::env::remove_var("TULIPROX_TEST_SAVE_BLOCKED_DEL");
    }

    #[test]
    fn a_list_that_lost_a_duplicate_keeps_its_env_reference() {
        std::env::set_var("TULIPROX_TEST_SAVE_COUNTRY", "de");
        let mut raw = serde_json::json!(["${env:TULIPROX_TEST_SAVE_COUNTRY}", "DE"]);
        super::mark_env_scalars(&mut raw, &serde_json::json!(["de", "DE"]), "");
        let mut target = serde_json::json!(["DE", "AT"]);
        let wanted = target.clone();

        super::keep_env_references(&mut target, &raw, &serde_json::json!(["DE"]), &wanted, &[]);

        assert_eq!(target, serde_json::json!(["\u{FDD0}${env:TULIPROX_TEST_SAVE_COUNTRY}", "AT"]));
        std::env::remove_var("TULIPROX_TEST_SAVE_COUNTRY");
    }

    #[test]
    fn a_list_that_lost_its_first_entry_takes_no_reference_from_it() {
        std::env::set_var("TULIPROX_TEST_SAVE_BLANK", "");
        std::env::set_var("TULIPROX_TEST_SAVE_LAND", "DE");
        let mut raw = serde_json::json!(["${env:TULIPROX_TEST_SAVE_BLANK}", "${env:TULIPROX_TEST_SAVE_LAND}"]);
        super::mark_env_scalars(&mut raw, &serde_json::json!(["", "DE"]), "");
        let mut target = serde_json::json!(["DE"]);
        let wanted = target.clone();

        super::keep_env_references(&mut target, &raw, &serde_json::json!(["DE"]), &wanted, &[]);

        assert_eq!(target[0], raw[1]);
        std::env::remove_var("TULIPROX_TEST_SAVE_BLANK");
        std::env::remove_var("TULIPROX_TEST_SAVE_LAND");
    }

    #[test]
    fn an_unchanged_rule_takes_no_reference_from_the_removed_rule_before_it() {
        let rule = |network: &str, proxy: &str| serde_json::json!({"networks": [network], "proxy": proxy});
        let raw = serde_json::json!([rule("10.0.0.0/8", "${env:MODE}"), rule("192.168.0.0/16", "redirect")]);
        let resolved = serde_json::json!([rule("10.0.0.0/8", "redirect"), rule("192.168.0.0/16", "redirect")]);
        let wanted = serde_json::json!([rule("192.168.0.0/16", "redirect"), rule("172.16.0.0/12", "reverse")]);
        let mut target = wanted.clone();

        super::keep_env_references(&mut target, &raw, &resolved, &wanted, &[]);

        assert_eq!(target, wanted);

        // The same when the rule with the reference moved and a new rule stands at its place.
        let raw = serde_json::json!([rule("10.0.0.0/8", "reverse"), rule("192.168.0.0/16", "${env:MODE}")]);
        let resolved = serde_json::json!([rule("10.0.0.0/8", "reverse"), rule("192.168.0.0/16", "redirect")]);
        let wanted = serde_json::json!([rule("192.168.0.0/16", "redirect"), rule("172.16.0.0/12", "redirect")]);
        let mut target = wanted.clone();

        super::keep_env_references(&mut target, &raw, &resolved, &wanted, &[]);

        let kept = serde_json::json!([rule("192.168.0.0/16", "${env:MODE}"), rule("172.16.0.0/12", "redirect")]);
        assert_eq!(target, kept);
    }

    #[test]
    fn a_new_rule_before_a_changed_rule_takes_no_reference() {
        let rule = |network: &str, proxy: &str| serde_json::json!({"networks": [network], "proxy": proxy});
        let raw = serde_json::json!([rule("10.0.0.0/8", "${env:MODE}")]);
        let resolved = serde_json::json!([rule("10.0.0.0/8", "redirect")]);
        for wanted in [
            serde_json::json!([rule("172.16.0.0/12", "redirect"), rule("10.0.0.0/8", "reverse")]),
            serde_json::json!([rule("172.16.0.0/12", "redirect"), rule("192.168.0.0/16", "reverse")]),
        ] {
            let mut target = wanted.clone();
            super::keep_env_references(&mut target, &raw, &resolved, &wanted, &[]);
            assert_eq!(target, wanted);
        }
    }

    #[test]
    fn a_new_rule_sharing_a_network_before_a_changed_rule_takes_no_reference() {
        let rule = |network: &str, proxy: &str| serde_json::json!({"networks": [network], "proxy": proxy});
        let raw = serde_json::json!([rule("${env:MODE}", "redirect")]);
        let resolved = serde_json::json!([rule("10.0.0.0/8", "redirect")]);
        let wanted = serde_json::json!([rule("10.0.0.0/8", "reverse"), rule("10.0.0.0/8", "direct")]);
        let mut target = wanted.clone();

        super::keep_env_references(&mut target, &raw, &resolved, &wanted, &[]);

        assert_eq!(target, wanted);
    }

    #[test]
    fn an_unchanged_rule_keeps_its_reference_next_to_a_new_rule_for_the_same_network() {
        let rule = |network: &str, proxy: &str| serde_json::json!({"networks": [network], "proxy": proxy});
        let raw = serde_json::json!([rule("${env:MODE}", "redirect")]);
        let resolved = serde_json::json!([rule("10.0.0.0/8", "redirect")]);
        let (unchanged, new) = (rule("10.0.0.0/8", "redirect"), rule("10.0.0.0/8", "reverse"));
        for (wanted, expected) in [
            (serde_json::json!([unchanged, new]), serde_json::json!([raw[0], new])),
            (serde_json::json!([new, unchanged]), serde_json::json!([new, raw[0]])),
        ] {
            let mut target = wanted.clone();
            super::keep_env_references(&mut target, &raw, &resolved, &wanted, &[]);
            assert_eq!(target, expected);
        }
    }

    #[test]
    fn a_network_that_lost_a_duplicate_keeps_its_env_reference() {
        std::env::set_var("TULIPROX_TEST_SAVE_NETWORK", "192.168.1.5/24");
        let mut raw = serde_json::json!(["${env:TULIPROX_TEST_SAVE_NETWORK}", "192.168.1.0/24"]);
        super::mark_env_scalars(&mut raw, &serde_json::json!(["192.168.1.5/24", "192.168.1.0/24"]), "");
        let mut target = serde_json::json!(["192.168.1.0/24", "10.0.0.0/8"]);
        let wanted = target.clone();

        super::keep_env_references(&mut target, &raw, &serde_json::json!(["192.168.1.0/24"]), &wanted, &[]);

        assert_eq!(target, serde_json::json!(["\u{FDD0}${env:TULIPROX_TEST_SAVE_NETWORK}", "10.0.0.0/8"]));
        std::env::remove_var("TULIPROX_TEST_SAVE_NETWORK");
    }

    #[test]
    fn a_changed_rule_keeps_its_reference_when_a_rule_is_added() {
        std::env::set_var("TULIPROX_TEST_SAVE_RULE_NET", "192.168.0.0/24");
        let rule = |network: &str, proxy: &str| serde_json::json!({"networks": [network], "proxy": proxy});
        let raw =
            serde_json::json!([rule("${env:TULIPROX_TEST_SAVE_RULE_NET}", "redirect"), rule("10.0.0.0/8", "reverse")]);
        let resolved = serde_json::json!([rule("192.168.0.0/24", "redirect"), rule("10.0.0.0/8", "reverse")]);
        let wanted = serde_json::json!([
            rule("192.168.0.0/24", "reverse"),
            rule("10.0.0.0/8", "reverse"),
            rule("172.16.0.0/12", "redirect")
        ]);
        let mut target = wanted.clone();

        super::keep_env_references(&mut target, &raw, &resolved, &wanted, &[]);

        let kept = serde_json::json!([
            rule("${env:TULIPROX_TEST_SAVE_RULE_NET}", "reverse"),
            rule("10.0.0.0/8", "reverse"),
            rule("172.16.0.0/12", "redirect")
        ]);
        assert_eq!(target, kept);
        std::env::remove_var("TULIPROX_TEST_SAVE_RULE_NET");
    }

    #[test]
    fn entries_with_the_same_value_keep_their_own_spelling() {
        std::env::set_var("TULIPROX_TEST_SAVE_DUP", "DE");
        let raw = serde_json::json!(["${env:TULIPROX_TEST_SAVE_DUP}", "DE"]);
        let resolved = serde_json::json!(["DE", "DE"]);
        let wanted = serde_json::json!(["DE", "DE"]);
        let mut target = wanted.clone();

        super::keep_env_references(&mut target, &raw, &resolved, &wanted, &[]);

        assert_eq!(target, serde_json::json!(["${env:TULIPROX_TEST_SAVE_DUP}", "DE"]));

        let raw = serde_json::json!(["DE", "${env:TULIPROX_TEST_SAVE_DUP}"]);
        let mut target = wanted.clone();
        super::keep_env_references(&mut target, &raw, &resolved, &wanted, &[]);
        assert_eq!(target, serde_json::json!(["DE", "${env:TULIPROX_TEST_SAVE_DUP}"]));
        std::env::remove_var("TULIPROX_TEST_SAVE_DUP");
    }

    #[tokio::test]
    async fn adding_a_list_entry_keeps_the_env_reference_of_the_others() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_SAVE_CIDR", "192.168.7.0/24");
        let yaml = format!(
            "{ALICE_YAML}        network_access:\n          allowed_networks:\n            - ${{env:TULIPROX_TEST_SAVE_CIDR}}\n"
        );
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        disable_auto_write(&app_config);
        let live = loaded_api_proxy(&app_config).await;
        let mut wanted = shared::model::ApiProxyConfigDto::from(&live);
        let networks = wanted.user[0].credentials[0]
            .network_access
            .as_mut()
            .and_then(|access| access.allowed_networks.as_mut())
            .expect("networks");
        networks.insert(0, "10.0.0.0/8".to_string());

        super::save_api_proxy_preserving_env(&proxy_path.to_string_lossy(), &dir.path().to_string_lossy(), &wanted)
            .await
            .expect("save");

        let text = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(text.contains("10.0.0.0/8"), "{text}");
        assert!(text.contains("${env:TULIPROX_TEST_SAVE_CIDR}"), "{text}");
        assert!(!text.contains("192.168.7.0/24"), "{text}");
        std::env::remove_var("TULIPROX_TEST_SAVE_CIDR");
    }

    #[tokio::test]
    async fn adding_a_rule_network_keeps_the_env_reference_of_the_others() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_SAVE_RULE_CIDR", "192.168.7.0/24");
        let yaml = format!(
            "{ALICE_YAML}        proxy_by_network:\n          - networks:\n              - ${{env:TULIPROX_TEST_SAVE_RULE_CIDR}}\n            proxy: redirect\n"
        );
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        disable_auto_write(&app_config);
        let live = loaded_api_proxy(&app_config).await;
        let mut wanted = shared::model::ApiProxyConfigDto::from(&live);
        let rule =
            wanted.user[0].credentials[0].proxy_by_network.as_mut().and_then(|rules| rules.first_mut()).expect("rule");
        rule.networks.insert(0, "10.0.0.0/8".to_string());

        super::save_api_proxy_preserving_env(&proxy_path.to_string_lossy(), &dir.path().to_string_lossy(), &wanted)
            .await
            .expect("save");

        let text = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(text.contains("10.0.0.0/8"), "{text}");
        assert!(text.contains("${env:TULIPROX_TEST_SAVE_RULE_CIDR}"), "{text}");
        assert!(!text.contains("192.168.7.0/24"), "{text}");
        std::env::remove_var("TULIPROX_TEST_SAVE_RULE_CIDR");
    }

    #[tokio::test]
    async fn a_parse_error_of_the_resolved_file_never_shows_the_secret() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_SAVE_YAML_PW", "[leaked-secret");
        let yaml = ALICE_YAML.replace("alicepass", "${env:TULIPROX_TEST_SAVE_YAML_PW}");
        let path = dir.path().join("api-proxy.yml");
        tokio::fs::write(&path, &yaml).await.expect("api-proxy.yml");
        let path = path.to_string_lossy();
        let backup_dir = dir.path().to_string_lossy();

        let err =
            super::save_api_proxy_preserving_env(&path, &backup_dir, &shared::model::ApiProxyConfigDto::default())
                .await
                .expect_err("refused");

        assert!(!err.to_string().contains("leaked-secret"), "secret in the error: {err}");
        assert_eq!(tokio::fs::read_to_string(path.as_ref()).await.expect("api-proxy.yml"), yaml);
        std::env::remove_var("TULIPROX_TEST_SAVE_YAML_PW");
    }

    #[tokio::test]
    async fn a_syntax_error_in_api_proxy_names_file_and_position_without_content() {
        let dir = tempdir().expect("temp dir");
        let yaml = ALICE_YAML.replace("alicepass", "\"plainsecret9");
        let path = dir.path().join("api-proxy.yml");
        tokio::fs::write(&path, &yaml).await.expect("api-proxy.yml");
        let path_text = path.to_string_lossy();

        let err = super::read_api_proxy_raw_and_resolved(&path_text).expect_err("syntax error must fail");
        let message = err.to_string();
        assert!(!message.contains("plainsecret9"), "secret in the error: {message}");
        assert!(message.contains(path_text.as_ref()), "file missing in the error: {message}");
        assert!(message.contains("line"), "line missing in the error: {message}");
    }

    #[tokio::test]
    async fn a_resolved_syntax_error_in_api_proxy_names_file_and_position_without_content() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_SAVE_YAML_PW2", "resolvedsecret7");
        let yaml = ALICE_YAML.replace("alicepass", "\"${env:TULIPROX_TEST_SAVE_YAML_PW2}");
        let path = dir.path().join("api-proxy.yml");
        tokio::fs::write(&path, &yaml).await.expect("api-proxy.yml");
        let path_text = path.to_string_lossy();

        let err = super::read_api_proxy_file(&path_text, true).expect_err("syntax error must fail");
        let message = err.to_string();
        assert!(!message.contains("resolvedsecret7"), "secret in the error: {message}");
        assert!(message.contains(path_text.as_ref()), "file missing in the error: {message}");
        assert!(message.contains("line"), "line missing in the error: {message}");
        std::env::remove_var("TULIPROX_TEST_SAVE_YAML_PW2");
    }

    #[tokio::test]
    async fn a_signing_secret_from_the_environment_may_start_with_a_slash() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_SLASH_SECRET", "/s3cr3t/value");
        std::env::set_var("TULIPROX_TEST_SLASH_HOST", "http://provider.example");
        std::env::set_var("TULIPROX_TEST_SLASH_LIMIT", "2");
        let path = dir.path().join("source.yml");
        let yaml = "inputs:\n  - name: plain\n    type: m3u\n    url: http://provider.example/a.m3u\n  - name: signed\n    type: m3u\n    url: ${env:TULIPROX_TEST_SLASH_HOST}/b.m3u\n    max_connections: ${env:TULIPROX_TEST_SLASH_LIMIT}\n    options:\n      redirect_signing:\n        secret: ${env:TULIPROX_TEST_SLASH_SECRET}\nsources: []\n";
        tokio::fs::write(&path, yaml).await.expect("source.yml");

        let sources = super::parse_sources_file_from_path(&path, true).await.expect("sources");
        assert_eq!(sources.inputs[1].url, "http://provider.example/b.m3u");
        assert_eq!(sources.inputs[1].max_connections, 2);
        let options = sources.inputs[1].options.as_ref().expect("options");
        let signing =
            tuliprox_core::model::RedirectSigningConfig::from(options.redirect_signing.as_ref().expect("signing"));
        assert_eq!(signing.secret, "/s3cr3t/value");
        std::env::remove_var("TULIPROX_TEST_SLASH_SECRET");
        std::env::remove_var("TULIPROX_TEST_SLASH_HOST");
        std::env::remove_var("TULIPROX_TEST_SLASH_LIMIT");
    }

    #[tokio::test]
    async fn a_syntax_error_in_sources_names_file_and_position_without_content() {
        let dir = tempdir().expect("temp dir");
        let path = dir.path().join("source.yml");
        let yaml = "inputs:\n  - name: demo\n    type: m3u\n    url: http://provider.example/test.m3u\n    password: \"plainsecret9\nsources: []\n";
        tokio::fs::write(&path, yaml).await.expect("source.yml");
        let path_text = path.to_string_lossy();

        let err = super::parse_sources_file_from_path(&path, true).await.expect_err("syntax error must fail");
        let message = err.to_string();
        assert!(!message.contains("plainsecret9"), "secret in the error: {message}");
        assert!(message.contains(path_text.as_ref()), "file missing in the error: {message}");
        assert!(message.contains("line"), "line missing in the error: {message}");
    }

    #[test]
    fn a_yaml_error_keeps_its_reason_but_no_value_of_the_file() {
        let message = |yaml: &str| {
            let err = shared::utils::yaml_from_str::<shared::model::SourcesConfigDto>(yaml).expect_err("broken yaml");
            super::yaml_error_without_content(&err)
        };

        let unknown = message("inputs:\n  - name: demo\n    passwort: plainsecret9\nsources: []\n");
        assert!(unknown.starts_with("unknown field at line 3"), "{unknown}");
        assert!(!unknown.contains("passwort") && !unknown.contains("plainsecret9"), "{unknown}");
        assert!(message("inputs:\n  - type: m3u\nsources: []\n").starts_with("missing field `name` at line"));
        for value in ["plainsecret9", "'plain\"secret9'", "47119", "'missing field `plainsecret9`'"] {
            let wrong_type = message(&format!("inputs: {value}\nsources: []\n"));
            assert!(wrong_type.contains("line 1"), "{wrong_type}");
            assert!(!wrong_type.contains("secret9") && !wrong_type.contains("47119"), "{wrong_type}");
        }
        for yaml in [
            "inputs:\n  - name: demo\n    type: plainsecret9\nsources: []\n",
            "inputs: []\nplainsecret9: 1\nplainsecret9: 2\nsources: []\n",
            "inputs: !plainsecret9 []\nsources: []\n",
        ] {
            if let Err(err) = shared::utils::yaml_from_str::<shared::model::SourcesConfigDto>(yaml) {
                let text = super::yaml_error_without_content(&err);
                assert!(!text.contains("plainsecret9"), "{text}");
            }
        }
    }

    #[tokio::test]
    async fn startup_loads_the_merged_templates_into_the_live_sources() {
        let dir = tempdir().expect("temp dir");
        let config_dir = dir.path().join("config");
        tokio::fs::create_dir_all(&config_dir).await.expect("config dir");
        tokio::fs::write(config_dir.join("config.yml"), "storage_dir: data\napi:\n  host: 0.0.0.0\n  port: 8901\n")
            .await
            .expect("config file");
        tokio::fs::write(
            config_dir.join("source.yml"),
            "templates:\n  - name: inline_group\n    value: Sports\ninputs:\n  - name: demo\n    type: m3u\n    url: http://provider.example/test.m3u\nsources:\n  - inputs: [demo]\n    targets:\n      - name: default\n        output:\n          - type: m3u\n",
        )
        .await
        .expect("source file");
        tokio::fs::write(config_dir.join("template.yml"), "templates:\n  - name: file_group\n    value: News\n")
            .await
            .expect("template file");
        tokio::fs::write(
            config_dir.join("mapping.yml"),
            "mappings:\n  templates:\n    - name: mapping_group\n      value: Docs\n  mapping:\n    - id: sports\n",
        )
        .await
        .expect("mapping file");

        let mut paths = ConfigPaths {
            home_path: config_dir.to_string_lossy().into_owned(),
            config_path: config_dir.to_string_lossy().into_owned(),
            storage_path: String::new(),
            config_file_path: config_dir.join("config.yml").to_string_lossy().into_owned(),
            sources_file_path: config_dir.join("source.yml").to_string_lossy().into_owned(),
            mapping_file_path: Some(config_dir.join("mapping.yml").to_string_lossy().into_owned()),
            mapping_files_used: None,
            template_file_path: Some(config_dir.join("template.yml").to_string_lossy().into_owned()),
            template_files_used: None,
            failover_file_path: None,
            api_proxy_file_path: config_dir.join("api-proxy.yml").to_string_lossy().into_owned(),
            custom_stream_response_path: None,
        };
        let app_config = super::read_initial_app_config(&mut paths, true, true, false).await.expect("app config");

        let mut names: Vec<String> = app_config
            .sources
            .load()
            .templates
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|template| template.name.clone())
            .collect();
        names.sort();
        assert_eq!(names, ["file_group", "inline_group", "mapping_group"]);
    }

    async fn history_filter_paths(config_dir: &Path, filter_yaml: &str) -> ConfigPaths {
        tokio::fs::create_dir_all(config_dir).await.expect("config dir");
        tokio::fs::write(
            config_dir.join("config.yml"),
            format!(
                "storage_dir: data\napi:\n  host: 0.0.0.0\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  stream_history:\n    stream_history_enabled: true\n{filter_yaml}"
            ),
        )
        .await
        .expect("config file");
        tokio::fs::write(
            config_dir.join("source.yml"),
            "templates:\n  - name: news_group\n    value: News\ninputs:\n  - name: demo\n    type: m3u\n    url: http://provider.example/test.m3u\nsources:\n  - inputs: [demo]\n    targets:\n      - name: default\n        output:\n          - type: m3u\n",
        )
        .await
        .expect("source file");
        ConfigPaths {
            home_path: config_dir.to_string_lossy().into_owned(),
            config_path: config_dir.to_string_lossy().into_owned(),
            storage_path: String::new(),
            config_file_path: config_dir.join("config.yml").to_string_lossy().into_owned(),
            sources_file_path: config_dir.join("source.yml").to_string_lossy().into_owned(),
            mapping_file_path: None,
            mapping_files_used: None,
            template_file_path: None,
            template_files_used: None,
            failover_file_path: None,
            api_proxy_file_path: config_dir.join("api-proxy.yml").to_string_lossy().into_owned(),
            custom_stream_response_path: None,
        }
    }

    #[tokio::test]
    async fn startup_compiles_stream_history_filter_with_templates() {
        let dir = tempdir().expect("temp dir");
        let mut paths = history_filter_paths(dir.path(), "    filter: 'Group = \"!news_group!\"'\n").await;
        let app_config = super::read_initial_app_config(&mut paths, true, true, false).await.expect("app config");
        let config = app_config.config.load();
        let stream_history = config
            .reverse_proxy
            .as_ref()
            .and_then(|reverse_proxy| reverse_proxy.stream_history.as_ref())
            .expect("stream history config");
        assert!(stream_history.filter.is_some(), "the templated filter must compile at load");
    }

    #[tokio::test]
    async fn startup_compiles_the_progress_filter_and_refuses_a_broken_one() {
        let dir = tempdir().expect("temp dir");
        let yaml = |filter: &str| format!("web_player:\n  progress_filter: '{filter}'\n");
        let mut paths = history_filter_paths(dir.path(), &yaml("Group = \"!news_group!\"")).await;
        let app_config = super::read_initial_app_config(&mut paths, true, true, false).await.expect("app config");
        let config = app_config.config.load();
        assert!(config.web_player.as_ref().is_some_and(|player| player.progress_filter.is_some()));

        for broken in ["Group = ", "plugin.my-plugin.is_match()"] {
            let mut paths = history_filter_paths(dir.path(), &yaml(broken)).await;
            let err = super::read_initial_app_config(&mut paths, true, true, false).await.expect_err("refused");
            assert!(err.to_string().contains("web_player.progress_filter"), "unexpected error: {err}");
        }
    }

    #[tokio::test]
    async fn startup_refuses_a_broken_stream_history_filter() {
        let dir = tempdir().expect("temp dir");
        let mut paths = history_filter_paths(dir.path(), "    filter: 'Group = '\n").await;
        let err = super::read_initial_app_config(&mut paths, true, true, false)
            .await
            .expect_err("a broken history filter must refuse the config");
        assert!(err.to_string().contains("stream_history.filter"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn startup_refuses_a_plugin_term_in_the_stream_history_filter() {
        let dir = tempdir().expect("temp dir");
        let mut paths = history_filter_paths(dir.path(), "    filter: 'plugin.my-plugin.is_match()'\n").await;
        let err = super::read_initial_app_config(&mut paths, true, true, false)
            .await
            .expect_err("a plugin term must refuse the config");
        assert!(err.to_string().contains("plugin.my-plugin.is_match()"), "unexpected error: {err}");
    }

    const TOLERANT_READ_SOURCE_YAML: &str = "inputs:\n  - name: demo\n    type: m3u\n    url: http://provider.example/test.m3u\nsources:\n  - inputs: [demo]\n    targets:\n      - name: default\n        filter: 'Group ~ \".*\"'\n        output:\n          - type: m3u\n";

    const TOLERANT_READ_VALID_MAPPING: &str =
        "mappings:\n  mapping:\n    - id: sports\n      mapper:\n        - filter: 'Name ~ \".*\"'\n          script: |\n            @Group = \"Sports\"\n";

    async fn tolerant_read_paths(config_dir: &Path, source_yaml: &str) -> (ConfigPaths, std::path::PathBuf) {
        tokio::fs::create_dir_all(config_dir).await.expect("config dir");
        tokio::fs::write(config_dir.join("config.yml"), "storage_dir: data\napi:\n  host: 127.0.0.1\n  port: 8901\n")
            .await
            .expect("config file");
        tokio::fs::write(config_dir.join("source.yml"), source_yaml).await.expect("source file");
        let mapping_path = config_dir.join("mapping.yml");
        let paths = ConfigPaths {
            home_path: config_dir.to_string_lossy().into_owned(),
            config_path: config_dir.to_string_lossy().into_owned(),
            storage_path: String::new(),
            config_file_path: config_dir.join("config.yml").to_string_lossy().into_owned(),
            sources_file_path: config_dir.join("source.yml").to_string_lossy().into_owned(),
            mapping_file_path: Some(mapping_path.to_string_lossy().into_owned()),
            mapping_files_used: None,
            template_file_path: Some(config_dir.join("template.yml").to_string_lossy().into_owned()),
            template_files_used: None,
            failover_file_path: None,
            api_proxy_file_path: config_dir.join("api-proxy.yml").to_string_lossy().into_owned(),
            custom_stream_response_path: None,
        };
        (paths, mapping_path)
    }

    fn assert_tolerant_sources(sources: &shared::model::SourcesConfigDto) {
        assert_eq!(sources.inputs[0].name.as_ref(), "demo");
        assert_eq!(sources.sources[0].targets[0].name, "default");
    }

    #[tokio::test]
    async fn tolerant_read_returns_broken_mapping_files_without_mappings() {
        let dir = tempdir().expect("temp dir");
        let (paths, mapping_path) = tolerant_read_paths(dir.path(), TOLERANT_READ_SOURCE_YAML).await;
        let broken_mapper =
            "mappings:\n  mapping:\n    - id: broken\n      mapper:\n        - filter: 'Name ~ \".*\"'\n          script: |\n            @Name =\n";
        for bytes in [
            "mappings:\n  mapping:\n    - id: \"sports\n".as_bytes().to_vec(),
            broken_mapper.as_bytes().to_vec(),
            vec![0xff, 0xfe, 0x00, 0x61],
        ] {
            tokio::fs::write(&mapping_path, &bytes).await.expect("mapping file");
            let dto = super::read_app_config_dto_tolerant(&paths, true, false)
                .await
                .expect("a broken mapping file must not fail the tolerant read");
            assert!(dto.mappings.is_none(), "mappings must be None for a broken mapping file");
            assert_tolerant_sources(&dto.sources);
        }
        let strict = super::read_app_config_dto(&paths, true, false).await;
        assert!(strict.is_err(), "the strict read must still fail for a broken mapping file");
    }

    #[tokio::test]
    async fn tolerant_read_keeps_a_valid_mapping_file() {
        let dir = tempdir().expect("temp dir");
        let (paths, mapping_path) = tolerant_read_paths(dir.path(), TOLERANT_READ_SOURCE_YAML).await;
        tokio::fs::write(&mapping_path, TOLERANT_READ_VALID_MAPPING).await.expect("mapping file");
        let dto = super::read_app_config_dto_tolerant(&paths, true, false).await.expect("valid read");
        let mappings = dto.mappings.expect("a valid mapping file stays in the answer");
        assert_eq!(mappings.mappings.mapping[0].id, "sports");
        assert_tolerant_sources(&dto.sources);
    }

    #[tokio::test]
    async fn tolerant_read_returns_unprepared_sources_when_a_mapping_template_is_missing() {
        let dir = tempdir().expect("temp dir");
        let source_yaml = "templates:\n  - name: source_group\n    value: \"!mapping_group!\"\ninputs:\n  - name: demo\n    type: m3u\n    url: http://provider.example/test.m3u\nsources:\n  - inputs: [demo]\n    targets:\n      - name: default\n        filter: 'Group ~ \"!source_group!\"'\n        output:\n          - type: m3u\n";
        let (paths, mapping_path) = tolerant_read_paths(dir.path(), source_yaml).await;
        let valid_mapping =
            "mappings:\n  templates:\n    - name: mapping_group\n      value: Docs\n  mapping:\n    - id: sports\n";
        tokio::fs::write(&mapping_path, valid_mapping).await.expect("mapping file");
        let dto = super::read_app_config_dto_tolerant(&paths, true, false).await.expect("valid read");
        assert!(dto.mappings.is_some(), "a valid mapping file stays in the answer");
        assert!(dto.templates.is_some(), "the mapping template stays in the answer");

        let broken_mapping =
            "mappings:\n  templates:\n    - name: mapping_group\n      value: Docs\n  mapping:\n    - id: \"sports\n";
        tokio::fs::write(&mapping_path, broken_mapping).await.expect("mapping file");
        let dto = super::read_app_config_dto_tolerant(&paths, true, false)
            .await
            .expect("a missing mapping template must not fail the tolerant read");
        assert!(dto.mappings.is_none());
        assert!(dto.templates.is_none(), "the template bundle falls back to none");
        assert!(dto.sources.templates.is_none(), "the inline templates move to the bundle as usual");
        assert_tolerant_sources(&dto.sources);

        let direct_use = source_yaml.replace("'Group ~ \"!source_group!\"'", "'!mapping_group!'");
        let direct_use = direct_use.replace("\"!mapping_group!\"", "Docs");
        tokio::fs::write(&paths.sources_file_path, direct_use).await.expect("source file");
        let dto = super::read_app_config_dto_tolerant(&paths, true, false)
            .await
            .expect("a target filter that uses the missing template must not fail the tolerant read");
        assert_tolerant_sources(&dto.sources);
    }

    #[tokio::test]
    async fn tolerant_read_still_fails_for_a_broken_source_file() {
        let dir = tempdir().expect("temp dir");
        let broken_source = "inputs:\n  - name: demo\n    type: m3u\n    url: http://provider.example/test.m3u\nsources:\n  - inputs: [missing]\n    targets:\n      - name: default\n        output:\n          - type: m3u\n";
        let (paths, mapping_path) = tolerant_read_paths(dir.path(), broken_source).await;
        tokio::fs::write(&mapping_path, TOLERANT_READ_VALID_MAPPING).await.expect("mapping file");
        let err = super::read_app_config_dto_tolerant(&paths, true, false)
            .await
            .expect_err("a broken source file must still fail");
        assert!(err.to_string().contains("missing"), "the source error names the input: {err}");
    }

    #[tokio::test]
    async fn tolerant_read_returns_a_broken_template_file_without_templates() {
        let dir = tempdir().expect("temp dir");
        let source_yaml = "inputs:\n  - name: demo\n    type: m3u\n    url: http://provider.example/test.m3u\nsources:\n  - inputs: [demo]\n    targets:\n      - name: default\n        filter: '!DOCS!'\n        output:\n          - type: m3u\n";
        let (paths, mapping_path) = tolerant_read_paths(dir.path(), source_yaml).await;
        let template_path = dir.path().join("template.yml");
        tokio::fs::write(&mapping_path, TOLERANT_READ_VALID_MAPPING).await.expect("mapping file");
        tokio::fs::write(&template_path, "templates:\n  - name: DOCS\n    value: 'Group ~ \"Docs\"'\n")
            .await
            .expect("template file");
        let dto = super::read_app_config_dto_tolerant(&paths, true, false).await.expect("valid read");
        assert_eq!(dto.templates.expect("templates").templates[0].name, "DOCS");

        tokio::fs::write(&template_path, "templates:\n  - name: \"broken\n").await.expect("template file");
        let dto = super::read_app_config_dto_tolerant(&paths, true, false)
            .await
            .expect("a broken template file must not fail the tolerant read");
        assert!(dto.templates.is_none());
        assert_eq!(dto.sources.sources[0].targets[0].filter, "!DOCS!".into(), "the filter stays as written");
        assert_tolerant_sources(&dto.sources);
        assert_eq!(dto.mappings.expect("the mappings use no template").mappings.mapping[0].id, "sports");
        let strict = super::read_app_config_dto(&paths, true, false).await;
        assert!(strict.is_err(), "the strict read must still fail for a broken template file");

        let cyclic = "templates:\n  - name: A\n    value: '!B!'\n  - name: B\n    value: '!A!'\n";
        tokio::fs::write(&template_path, cyclic).await.expect("template file");
        let dto = super::read_app_config_dto_tolerant(&paths, true, false)
            .await
            .expect("templates that refer to each other must not fail the tolerant read");
        assert!(dto.templates.is_none());
        assert_eq!(dto.mappings.expect("the mappings use no template").mappings.mapping[0].id, "sports");
        assert_tolerant_sources(&dto.sources);
        assert!(super::read_app_config_dto(&paths, true, false).await.is_err(), "the strict read rejects the cycle");
    }

    #[tokio::test]
    async fn a_config_save_writes_no_account_of_the_user_db_to_the_file() {
        let dir = tempdir().expect("temp dir");
        let backup_dir = dir.path().to_string_lossy();
        let wanted = shared::model::ApiProxyConfigDto {
            use_user_db: true,
            user: vec![shared::model::TargetUserDto {
                target: "default".to_string(),
                credentials: vec![shared::model::ProxyUserCredentialsDto {
                    username: "dbuser".to_string(),
                    password: "db-secret".to_string(),
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        std::env::set_var("TULIPROX_TEST_SAVE_FILE_PW", "alicepass");
        let file_yaml = ALICE_YAML.replace("alicepass", "${env:TULIPROX_TEST_SAVE_FILE_PW}");
        for (name, existing) in [("missing.yml", None), ("existing.yml", Some(file_yaml.as_str()))] {
            let path = dir.path().join(name);
            if let Some(yaml) = existing {
                tokio::fs::write(&path, yaml).await.expect("api-proxy.yml");
            }

            super::save_api_proxy_preserving_env(&path.to_string_lossy(), &backup_dir, &wanted).await.expect("save");

            let text = tokio::fs::read_to_string(&path).await.expect("api-proxy.yml");
            assert!(!text.contains("db-secret"), "{name}: {text}");
            assert_eq!(text.contains("${env:TULIPROX_TEST_SAVE_FILE_PW}"), existing.is_some(), "{name}: {text}");
            assert!(!text.contains("alicepass"), "{name}: {text}");
        }
        std::env::remove_var("TULIPROX_TEST_SAVE_FILE_PW");
    }

    #[tokio::test]
    async fn deleting_a_user_keeps_the_env_reference_of_the_rest() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_SAVE_DELETE_PW", "delete-secret-value");
        let yaml = "server:\n  - name: default\n    protocol: http\n    host: localhost\n    port: 8901\n    timezone: UTC\n    message: ''\n    path: /\nuser:\n  - target: default\n    credentials:\n      - username: alice\n        password: \"${env:TULIPROX_TEST_SAVE_DELETE_PW}\"\n        subsonic_password: alice-music\n      - username: bob\n        password: bobpass\n        subsonic_password: bob-music\n";
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), yaml).await;
        disable_auto_write(&app_config);
        let mut api_proxy = loaded_api_proxy(&app_config).await;
        api_proxy.user[0].credentials.retain(|cred| cred.username != "bob");

        super::save_api_users(&app_config, &api_proxy).await.expect("save");

        let text = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(text.contains("${env:TULIPROX_TEST_SAVE_DELETE_PW}"), "env reference lost: {text}");
        assert!(!text.contains("delete-secret-value"), "secret written to the file: {text}");
        assert!(!text.contains("bobpass"), "deleted user kept: {text}");
        let loaded = super::read_api_proxy_config(&app_config, true).await.expect("reload").expect("found");
        assert_eq!(
            accounts_of(&loaded.user),
            vec![("default".to_string(), "alice".to_string(), "delete-secret-value".to_string())]
        );
        std::env::remove_var("TULIPROX_TEST_SAVE_DELETE_PW");
    }

    #[tokio::test]
    async fn saving_users_keeps_the_env_reference_of_an_untouched_server() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_SAVE_SERVER_HOST", "proxy.internal.example");
        let yaml = ALICE_YAML.replace("host: localhost", "host: \"${env:TULIPROX_TEST_SAVE_SERVER_HOST}\"");
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        disable_auto_write(&app_config);
        let mut api_proxy = loaded_api_proxy(&app_config).await;
        api_proxy.user[0].credentials.push(std::sync::Arc::new(db_credential("bob", "bobpass", "bob-music")));

        super::save_api_users(&app_config, &api_proxy).await.expect("save");

        let text = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(text.contains("${env:TULIPROX_TEST_SAVE_SERVER_HOST}"), "env reference lost: {text}");
        assert!(!text.contains("proxy.internal.example"), "resolved host written to the file: {text}");
        let loaded = super::read_api_proxy_config(&app_config, true).await.expect("reload").expect("found");
        assert_eq!(loaded.server[0].host, "proxy.internal.example");
        assert_eq!(user_names(&loaded.user), ["alice", "bob"]);
        std::env::remove_var("TULIPROX_TEST_SAVE_SERVER_HOST");
    }

    #[tokio::test]
    async fn saving_users_is_refused_when_the_api_proxy_file_cannot_be_read() {
        let dir = tempdir().expect("temp dir");
        std::env::set_var("TULIPROX_TEST_SAVE_BROKEN_PW", "broken-secret-value");
        let yaml = ALICE_YAML.replace("alicepass", "${env:TULIPROX_TEST_SAVE_BROKEN_PW}");
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        disable_auto_write(&app_config);
        let mut api_proxy = loaded_api_proxy(&app_config).await;
        api_proxy.user[0].credentials.push(std::sync::Arc::new(db_credential("bob", "bobpass", "bob-music")));
        tokio::fs::write(&proxy_path, "user: [").await.expect("break api-proxy.yml");

        let err = super::save_api_users(&app_config, &api_proxy).await.expect_err("refused");

        assert_eq!(tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml"), "user: [");
        assert!(!err.to_string().contains("broken-secret-value"), "secret in the error: {err}");
        std::env::remove_var("TULIPROX_TEST_SAVE_BROKEN_PW");
    }

    #[tokio::test]
    async fn saving_users_is_refused_when_the_user_db_was_not_loaded() {
        for readable in [true, false] {
            let dir = tempdir().expect("temp dir");
            let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), ALICE_YAML).await;
            disable_auto_write(&app_config);
            let mut api_proxy = super::read_api_proxy_config(&app_config, true).await.expect("load").expect("found");
            app_config.set_api_proxy(api_proxy.clone()).expect("publish");
            let db_path = tuliprox_repository::get_api_user_db_path(&app_config);
            if readable {
                let db_users = vec![tuliprox_core::model::TargetUser {
                    target: "default".to_string(),
                    credentials: vec![std::sync::Arc::new(db_credential("bob", "bobpass", "bob-music"))],
                }];
                tuliprox_repository::store_api_user(&app_config, &db_users).await.expect("seed user db");
            } else {
                tokio::fs::create_dir_all(&db_path).await.expect("unreadable user db");
            }

            api_proxy.user.clear();
            super::save_api_users(&app_config, &api_proxy).await.expect_err("refused");

            assert_eq!(tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml"), ALICE_YAML);
            assert!(db_path.exists());
        }
    }

    #[tokio::test]
    async fn saving_users_to_the_db_is_refused_when_the_file_cannot_be_read() {
        let dir = tempdir().expect("temp dir");
        let (proxy_path, app_config) =
            seed_proxy_and_sources(dir.path(), &format!("use_user_db: true\n{ALICE_YAML}")).await;
        disable_auto_write(&app_config);
        let mut api_proxy = super::read_api_proxy_config(&app_config, true).await.expect("load").expect("found");
        app_config.set_api_proxy(api_proxy.clone()).expect("publish");
        tuliprox_repository::store_api_user(&app_config, &api_proxy.user).await.expect("seed user db");
        tokio::fs::write(&proxy_path, "user: [").await.expect("break api-proxy.yml");

        api_proxy.user.clear();
        super::save_api_users(&app_config, &api_proxy).await.expect_err("refused");

        let stored = tuliprox_repository::load_api_user(&app_config).await.expect("user db");
        assert_eq!(user_names(&stored), ["alice"]);
    }

    #[tokio::test]
    async fn a_sources_save_keeps_the_templates_of_the_template_file() {
        use shared::model::TemplateValue;
        use std::sync::Arc;

        let dir = tempfile::tempdir().expect("tempdir");
        let template_file = dir.path().join("template.yml");
        let sources_file = dir.path().join("source.yml");
        std::fs::write(&template_file, "templates:\n  - name: FILE\n    value: 'Group ~ \"${env:HOME}/file\"'\n")
            .unwrap();
        std::fs::write(
            &sources_file,
            "templates:\n  - name: INLINE\n    value: 'Group ~ \"${env:HOME}/inline\"'\ninputs:\n  - name: demo\n    type: m3u\n    url: http://provider.example/test.m3u\n    max_connections: ${env:TULIPROX_TEST_TEMPLATE_LIMIT}\nsources: []\n",
        )
        .unwrap();
        std::env::set_var("TULIPROX_TEST_TEMPLATE_LIMIT", "2");
        let app_config = Arc::new(test_app_config_with_proxy(&dir.path().join("api-proxy.yml")));
        let mut paths = app_config.paths.load_full().as_ref().clone();
        paths.config_path = dir.path().to_string_lossy().into_owned();
        paths.sources_file_path = sources_file.to_string_lossy().into_owned();
        paths.template_file_path = Some(template_file.to_string_lossy().into_owned());
        paths.mapping_file_path = None;
        app_config.paths.store(Arc::new(paths));

        // The web UI sends the sources without templates.
        let (templates, _prepared) =
            super::validate_source_config_for_persist(&app_config, &SourcesConfigDto::default())
                .await
                .expect("valid sources");
        let templates = templates.expect("inline templates to move");
        std::env::remove_var("TULIPROX_TEST_TEMPLATE_LIMIT");
        super::persist_templates_config(&app_config, &templates).await.expect("templates saved");

        let (_, saved) = super::read_templates_file(&template_file.to_string_lossy(), false).unwrap().unwrap();
        let saved: Vec<_> =
            saved.templates.iter().map(|template| (template.name.clone(), template.value.clone())).collect();
        assert_eq!(
            saved,
            vec![
                ("FILE".to_string(), TemplateValue::Single("Group ~ \"${env:HOME}/file\"".to_string())),
                ("INLINE".to_string(), TemplateValue::Single("Group ~ \"${env:HOME}/inline\"".to_string())),
            ]
        );
    }

    fn disable_auto_write(app_config: &tuliprox_core::model::AppConfig) {
        let mut config = (**app_config.config.load()).clone();
        config.config_auto_write_disabled = true;
        app_config.config.store(std::sync::Arc::new(config));
    }

    #[tokio::test]
    async fn strict_read_never_assigns_ids_or_touches_state_files() {
        let dir = tempdir().expect("temp dir");
        let storage = dir.path().join("storage");
        let username_file = state_file_path(&storage, "alice");
        std::fs::create_dir_all(username_file.parent().expect("users dir")).expect("users dir");
        std::fs::write(&username_file, b"{}").expect("username-keyed state file");

        let (_proxy_path, app_config) = seed_proxy_and_sources(dir.path(), ALICE_YAML).await;
        set_storage_path(&app_config, &storage);

        let api_proxy =
            super::read_api_proxy_config(&app_config, true).await.expect("strict read").expect("api proxy found");
        assert_eq!(api_proxy.user[0].credentials[0].music_id, None, "a reload never assigns ids");
        assert_eq!(
            std::fs::read(&username_file).expect("username-keyed file stays"),
            b"{}",
            "a reload never writes or moves state files"
        );
    }

    #[tokio::test]
    async fn prepare_users_fails_when_user_db_is_unreadable() {
        let dir = tempdir().expect("temp dir");
        let (_proxy_path, app_config) = seed_proxy_and_sources(dir.path(), ALICE_YAML).await;
        let db_path = tuliprox_repository::get_api_user_db_path(&app_config);
        tokio::fs::write(&db_path, b"garbage bytes that are not a user database".repeat(64))
            .await
            .expect("write corrupt user db");
        let mut dto = shared::model::AppConfigDto {
            api_proxy: Some(shared::model::ApiProxyConfigDto { use_user_db: true, ..Default::default() }),
            ..Default::default()
        };

        let result = super::prepare_users(&mut dto, &app_config).await;

        assert!(result.is_err(), "prepare_users must fail on an unreadable user db: {result:?}");
    }

    #[tokio::test]
    async fn strict_read_rejects_cross_target_db_duplicate_and_keeps_both_stores() {
        let dir = tempdir().expect("temp dir");
        let yaml = "server:\n  - name: main\n    protocol: http\n    host: localhost\n    port: 8901\n    timezone: UTC\n    message: ''\n    path: /\nuser:\n  - target: main\n    credentials:\n      - username: alice\n        password: alicepass\n        subsonic_password: alice-music\n      - username: bob\n        password: bobpass\n        subsonic_password: bob-music\n";
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), yaml).await;
        let db_users = vec![tuliprox_core::model::TargetUser {
            target: "other".to_string(),
            credentials: vec![std::sync::Arc::new(db_credential("alice", "otherpass", "bob-music"))],
        }];
        tuliprox_repository::store_api_user(&app_config, &db_users).await.expect("seed user db");
        let db_path = tuliprox_repository::get_api_user_db_path(&app_config);
        assert!(db_path.exists(), "seeded user db exists");

        let result = super::read_api_proxy_config(&app_config, true).await;

        assert!(result.is_err(), "cross-target merged duplicate must fail the strict read: {result:?}");
        let after = tokio::fs::read(&proxy_path).await.expect("read api-proxy.yml");
        assert_eq!(after, yaml.as_bytes(), "api-proxy.yml stays untouched when validation fails");
        assert!(db_path.exists(), "user db stays in place when validation fails");
    }

    #[tokio::test]
    async fn strict_read_with_merged_duplicate_writes_no_plans_file() {
        let dir = tempdir().expect("temp dir");
        let yaml = "server:\n  - name: default\n    protocol: http\n    host: localhost\n    port: 8901\n    timezone: UTC\n    message: ''\n    path: /\nuser:\n  - target: default\n    credentials:\n      - username: alice\n        password: alicepass\n        subsonic_password: musicpass\nplans:\n  - name: legacy_plan\n    player_features:\n      recording_quota: 20GB\n";
        let (_proxy_path, app_config) = seed_proxy_and_sources(dir.path(), yaml).await;
        let db_users = vec![tuliprox_core::model::TargetUser {
            target: "default".to_string(),
            credentials: vec![std::sync::Arc::new(db_credential("mallory", "mallorypass", "musicpass"))],
        }];
        tuliprox_repository::store_api_user(&app_config, &db_users).await.expect("seed user db");
        let plans_path = super::plans_file_path(dir.path().join("api-proxy.yml").to_str().expect("utf-8 path"));

        let result = super::read_api_proxy_config(&app_config, true).await;

        assert!(result.is_err(), "merged duplicate must fail the strict read: {result:?}");
        assert!(!plans_path.exists(), "a rejected strict read writes no plans file");
    }

    async fn save_ui_config(dir: &Path, yaml: &str, mutate: impl Fn(&mut serde_json::Value)) -> String {
        let file = dir.join("config.yml");
        std::fs::write(&file, yaml).expect("write config.yml");
        let resolved = super::read_config_file(file.to_str().expect("utf-8 path"), true, false).expect("read back");
        let mut json = serde_json::to_value(&resolved).expect("to json");
        mutate(&mut json);
        let mut wanted: shared::model::ConfigDto = serde_json::from_value(json).expect("from json");
        wanted.prepare(false).expect("prepare wanted");
        super::save_main_config(
            file.to_str().expect("utf-8 path"),
            dir.join("backup").to_str().expect("utf-8"),
            &wanted,
        )
        .await
        .expect("save config");
        tokio::fs::read_to_string(&file).await.expect("read written config")
    }

    async fn save_ui_sources(dir: &Path, yaml: &str, mutate: impl Fn(&mut serde_json::Value)) -> String {
        let file = dir.join("source.yml");
        tokio::fs::write(&file, yaml).await.expect("write source.yml");
        let mut resolved = super::parse_sources_file_from_path(&file, true).await.expect("read back");
        let _ = resolved.prepare(false, None, None);
        super::prepare_sources_batch(&mut resolved, false).await.expect("prepare batch");
        let mut json = serde_json::to_value(&resolved).expect("to json");
        mutate(&mut json);
        let dto: SourcesConfigDto = serde_json::from_value(json).expect("from json");
        let sanitized = super::sanitize_sources_for_persist(dto).await;
        super::save_sources_config(
            file.to_str().expect("utf-8 path"),
            dir.join("backup").to_str().expect("utf-8"),
            &sanitized,
            None,
        )
        .await
        .expect("save sources");
        tokio::fs::read_to_string(&file).await.expect("read written sources")
    }

    fn raw_input_passwords(text: &str) -> Vec<(String, String)> {
        let raw: serde_json::Value = shared::utils::yaml_from_str(text).expect("parse written sources");
        raw["inputs"]
            .as_array()
            .expect("inputs")
            .iter()
            .map(|input| {
                (
                    input["name"].as_str().expect("name").to_string(),
                    input["password"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect()
    }

    const UI_CONFIG_YAML: &str = "api:\n  host: 127.0.0.1\n  port: ${env:TPXU1_PORT}\nprocess_parallel: ${env:TPXU1_BOOL}\nstorage_dir: /tmp/tpxu1-storage\ndefault_user_agent: \"Agent-${env:TPXU1_AGENT}-x\"\nweb_ui:\n  auth:\n    issuer: test\n    secret: ${env:TPXU1_WEB_SECRET}\nreverse_proxy:\n  rewrite_secret: ${env:TPXU1_REWRITE}\n  geoip:\n    enabled: false\nmessaging:\n  telegram:\n    bot_token: ${env:TPXU1_BOT}\n    chat_ids: [\"1\"]\n";

    fn set_ui_config_env() {
        std::env::set_var("TPXU1_PORT", "18971");
        std::env::set_var("TPXU1_BOOL", "true");
        std::env::set_var("TPXU1_AGENT", "agent-1");
        std::env::set_var("TPXU1_WEB_SECRET", "web-secret-value-1");
        std::env::set_var("TPXU1_REWRITE", "0123456789abcdef0123456789abcdef");
        std::env::set_var("TPXU1_BOT", "bot-token-value-1");
    }

    fn clear_ui_config_env() {
        for name in ["TPXU1_PORT", "TPXU1_BOOL", "TPXU1_AGENT", "TPXU1_WEB_SECRET", "TPXU1_REWRITE", "TPXU1_BOT"] {
            std::env::remove_var(name);
        }
    }

    #[tokio::test]
    async fn a_config_save_keeps_env_references_of_unchanged_secrets() {
        set_ui_config_env();
        let dir = tempdir().expect("temp dir");
        let text = save_ui_config(dir.path(), UI_CONFIG_YAML, |json| {
            json["reverse_proxy"]["geoip"]["enabled"] = serde_json::json!(true);
        })
        .await;
        for reference in ["TPXU1_PORT", "TPXU1_BOOL", "TPXU1_WEB_SECRET", "TPXU1_REWRITE", "TPXU1_BOT"] {
            assert!(text.contains(&format!("${{env:{reference}}}")), "reference {reference} lost: {text}");
        }
        assert!(text.contains("${env:TPXU1_AGENT}"), "part reference lost: {text}");
        for resolved in
            ["web-secret-value-1", "bot-token-value-1", "Agent-agent-1-x", "0123456789abcdef0123456789abcdef"]
        {
            assert!(!text.contains(resolved), "resolved value written: {text}");
        }
        assert!(text.contains("enabled: true"), "the unrelated change is written: {text}");
        let reread = super::read_config_file(dir.path().join("config.yml").to_str().expect("utf-8"), true, false)
            .expect("reread");
        assert_eq!(reread.web_ui.expect("web ui").auth.expect("auth").secret, "web-secret-value-1");
        assert_eq!(reread.messaging.expect("messaging").telegram.expect("telegram").bot_token, "bot-token-value-1");
        clear_ui_config_env();
    }

    #[tokio::test]
    async fn a_changed_config_secret_is_written_as_entered() {
        for (name, value) in [
            ("TPXU2_PORT", "18971"),
            ("TPXU2_BOOL", "true"),
            ("TPXU2_AGENT", "agent-1"),
            ("TPXU2_WEB_SECRET", "web-secret-value-1"),
            ("TPXU2_REWRITE", "0123456789abcdef0123456789abcdef"),
            ("TPXU2_BOT", "bot-token-value-1"),
        ] {
            std::env::set_var(name, value);
        }
        let yaml = UI_CONFIG_YAML.replace("TPXU1", "TPXU2");
        let dir = tempdir().expect("temp dir");
        let text = save_ui_config(dir.path(), &yaml, |json| {
            json["messaging"]["telegram"]["bot_token"] = serde_json::json!("changed-token-9");
            json["api"]["port"] = serde_json::json!(18972);
            json["process_parallel"] = serde_json::json!(false);
        })
        .await;
        assert!(text.contains("changed-token-9"), "changed secret missing: {text}");
        assert!(!text.contains("TPXU2_BOT"), "changed secret kept its reference: {text}");
        assert!(!text.contains("TPXU2_PORT"), "changed port kept its reference: {text}");
        assert!(!text.contains("TPXU2_BOOL"), "changed bool kept its reference: {text}");
        assert!(text.contains("18972"), "changed port missing: {text}");
        assert!(text.contains("${env:TPXU2_WEB_SECRET}"), "unchanged secret lost its reference: {text}");
        for name in ["TPXU2_PORT", "TPXU2_BOOL", "TPXU2_AGENT", "TPXU2_WEB_SECRET", "TPXU2_REWRITE", "TPXU2_BOT"] {
            std::env::remove_var(name);
        }
    }

    #[tokio::test]
    async fn a_config_secret_with_special_characters_keeps_its_reference() {
        std::env::set_var("TPXU3_BOT", "p#ss: word 'x'");
        let dir = tempdir().expect("temp dir");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: /tmp/tpxu3-storage\nmessaging:\n  telegram:\n    bot_token: \"${env:TPXU3_BOT}\"\n    chat_ids: [\"1\"]\n";
        let text = save_ui_config(dir.path(), yaml, |json| {
            json["process_parallel"] = serde_json::json!(true);
        })
        .await;
        assert!(text.contains("${env:TPXU3_BOT}"), "reference lost: {text}");
        assert!(!text.contains("p#ss: word"), "resolved value written: {text}");
        let reread = super::read_config_file(dir.path().join("config.yml").to_str().expect("utf-8"), true, false)
            .expect("reread");
        assert_eq!(reread.messaging.expect("messaging").telegram.expect("telegram").bot_token, "p#ss: word 'x'");
        std::env::remove_var("TPXU3_BOT");
    }

    #[tokio::test]
    async fn an_old_flat_key_reference_moves_to_its_block() {
        std::env::set_var("TPXU4_PATH", "/srv/tpxu4-responses");
        let dir = tempdir().expect("temp dir");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: /tmp/tpxu4-storage\ncustom_stream_response_path: ${env:TPXU4_PATH}\n";
        let text = save_ui_config(dir.path(), yaml, |json| {
            json["process_parallel"] = serde_json::json!(true);
        })
        .await;
        assert!(text.contains("${env:TPXU4_PATH}"), "flat reference lost: {text}");
        assert!(!text.contains("custom_stream_response_path"), "flat key written twice: {text}");
        assert!(!text.contains("/srv/tpxu4-responses"), "resolved path written: {text}");
        let reread = super::read_config_file(dir.path().join("config.yml").to_str().expect("utf-8"), true, false)
            .expect("reread");
        assert_eq!(reread.custom_stream_response.path.as_deref(), Some("/srv/tpxu4-responses"));
        std::env::remove_var("TPXU4_PATH");
    }

    #[tokio::test]
    async fn a_config_save_keeps_a_reference_with_an_unset_variable() {
        std::env::remove_var("TPXU5_UNSET");
        let dir = tempdir().expect("temp dir");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: /tmp/tpxu5-storage\nweb_ui:\n  auth:\n    issuer: test\n    secret: \"${env:TPXU5_UNSET}\"\n";
        let text = save_ui_config(dir.path(), yaml, |json| {
            json["process_parallel"] = serde_json::json!(true);
        })
        .await;
        assert!(text.contains("${env:TPXU5_UNSET}"), "unset reference lost: {text}");
    }

    #[tokio::test]
    async fn a_config_save_refuses_an_unparseable_file_without_showing_a_value() {
        let dir = tempdir().expect("temp dir");
        let file = dir.path().join("config.yml");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nweb_ui:\n  auth:\n    secret: \"plainsecret9\n";
        tokio::fs::write(&file, yaml).await.expect("write config");
        let mut wanted = shared::model::ConfigDto::default();
        wanted.api.host = "127.0.0.1".to_string();
        let error = super::save_main_config(
            file.to_str().expect("utf-8"),
            dir.path().join("backup").to_str().expect("utf-8"),
            &wanted,
        )
        .await
        .expect_err("an unparseable file must not be overwritten");
        assert!(!error.to_string().contains("plainsecret9"), "secret in the error: {error}");
        assert!(error.to_string().contains("config.yml"), "file missing in the error: {error}");
        assert_eq!(tokio::fs::read_to_string(&file).await.expect("read config"), yaml);
    }

    #[tokio::test]
    async fn a_first_config_save_writes_a_missing_file_as_wanted() {
        let dir = tempdir().expect("temp dir");
        let file = dir.path().join("config.yml");
        let mut wanted = shared::model::ConfigDto::default();
        wanted.api.host = "127.0.0.1".to_string();
        wanted.api.port = 18973;
        super::save_main_config(
            file.to_str().expect("utf-8"),
            dir.path().join("backup").to_str().expect("utf-8"),
            &wanted,
        )
        .await
        .expect("first save");
        let text = tokio::fs::read_to_string(&file).await.expect("read config");
        assert!(text.contains("18973"), "wanted config missing: {text}");
    }

    const UI_SOURCES_YAML: &str = "epg_sources:\n  - name: guide1\n    url: ${env:TPXS_EPG_URL}\ninputs:\n  - name: alpha\n    type: xtream\n    url: ${env:TPXS_ALPHA_URL}\n    username: ${env:TPXS_ALPHA_USER}\n    password: ${env:TPXS_ALPHA_PASS}\n    panel_api:\n      url: ${env:TPXS_PANEL_URL}\n      api_key: ${env:TPXS_PANEL_KEY}\n    epg:\n      sources:\n        - url: ${env:TPXS_EPG_SRC_URL}\n          priority: 1\n    aliases:\n      - name: alpha2\n        url: ${env:TPXS_ALIAS_URL}\n        username: ${env:TPXS_ALIAS_USER}\n        password: ${env:TPXS_ALIAS_PASS}\n  - name: beta\n    type: xtream\n    url: https://beta.example/b.m3u\n    username: betauser\n    password: ${env:TPXS_BETA_PASS}\nsources: []\n";

    fn set_ui_sources_env() {
        for (name, value) in [
            ("TPXS_EPG_URL", "https://epg.example/guide.xml"),
            ("TPXS_ALPHA_URL", "https://alpha.example/x"),
            ("TPXS_ALPHA_USER", "alpha-user-1"),
            ("TPXS_ALPHA_PASS", "alpha-pass-1"),
            ("TPXS_PANEL_URL", "https://panel.example/api"),
            ("TPXS_PANEL_KEY", "panel-key-1"),
            ("TPXS_EPG_SRC_URL", "https://epg.example/alpha.xml"),
            ("TPXS_ALIAS_URL", "https://alias.example/x"),
            ("TPXS_ALIAS_USER", "alias-user-1"),
            ("TPXS_ALIAS_PASS", "alias-pass-1"),
            ("TPXS_BETA_PASS", "beta-pass-1"),
        ] {
            std::env::set_var(name, value);
        }
    }

    fn clear_ui_sources_env() {
        for name in [
            "TPXS_EPG_URL",
            "TPXS_ALPHA_URL",
            "TPXS_ALPHA_USER",
            "TPXS_ALPHA_PASS",
            "TPXS_PANEL_URL",
            "TPXS_PANEL_KEY",
            "TPXS_EPG_SRC_URL",
            "TPXS_ALIAS_URL",
            "TPXS_ALIAS_USER",
            "TPXS_ALIAS_PASS",
            "TPXS_BETA_PASS",
        ] {
            std::env::remove_var(name);
        }
    }

    #[tokio::test]
    async fn a_sources_save_keeps_env_references_of_inputs_aliases_panel_and_epg() {
        set_ui_sources_env();
        let dir = tempdir().expect("temp dir");
        let text = save_ui_sources(dir.path(), UI_SOURCES_YAML, |json| {
            json["inputs"][1]["enabled"] = serde_json::json!(false);
        })
        .await;
        for reference in [
            "TPXS_EPG_URL",
            "TPXS_ALPHA_URL",
            "TPXS_ALPHA_USER",
            "TPXS_ALPHA_PASS",
            "TPXS_PANEL_URL",
            "TPXS_PANEL_KEY",
            "TPXS_EPG_SRC_URL",
            "TPXS_ALIAS_URL",
            "TPXS_ALIAS_USER",
            "TPXS_ALIAS_PASS",
            "TPXS_BETA_PASS",
        ] {
            assert!(text.contains(&format!("${{env:{reference}}}")), "reference {reference} lost: {text}");
        }
        for resolved in ["alpha-pass-1", "alias-pass-1", "beta-pass-1", "panel-key-1", "https://alpha.example/x"] {
            assert!(!text.contains(resolved), "resolved value written: {text}");
        }
        clear_ui_sources_env();
    }

    fn three_input_yaml(prefix: &str) -> String {
        format!(
            "inputs:\n  - name: alpha\n    type: xtream\n    url: https://alpha.example/a.m3u\n    password: ${{env:{prefix}_A}}\n  - name: beta\n    type: xtream\n    url: https://beta.example/b.m3u\n    password: ${{env:{prefix}_B}}\n  - name: gamma\n    type: xtream\n    url: https://gamma.example/g.m3u\n    password: ${{env:{prefix}_G}}\nsources: []\n"
        )
    }

    #[tokio::test]
    async fn a_sources_save_pairs_references_by_input_name() {
        for name in ["TPXR_A", "TPXR_B", "TPXR_G"] {
            std::env::set_var(name, format!("pw-{name}"));
        }
        let reorder_dir = tempdir().expect("temp dir");
        let text = save_ui_sources(reorder_dir.path(), &three_input_yaml("TPXR"), |json| {
            let inputs = json["inputs"].as_array().expect("inputs").clone();
            json["inputs"] = serde_json::json!([inputs[2], inputs[0], inputs[1]]);
        })
        .await;
        assert_eq!(
            raw_input_passwords(&text),
            [
                ("gamma".to_string(), "${env:TPXR_G}".to_string()),
                ("alpha".to_string(), "${env:TPXR_A}".to_string()),
                ("beta".to_string(), "${env:TPXR_B}".to_string()),
            ]
        );

        let remove_dir = tempdir().expect("temp dir");
        let text = save_ui_sources(remove_dir.path(), &three_input_yaml("TPXR"), |json| {
            json["inputs"].as_array_mut().expect("inputs").remove(1);
        })
        .await;
        assert_eq!(
            raw_input_passwords(&text),
            [("alpha".to_string(), "${env:TPXR_A}".to_string()), ("gamma".to_string(), "${env:TPXR_G}".to_string())]
        );

        let add_dir = tempdir().expect("temp dir");
        let text = save_ui_sources(add_dir.path(), &three_input_yaml("TPXR"), |json| {
            let mut added = json["inputs"][1].clone();
            added["name"] = serde_json::json!("delta");
            added["password"] = serde_json::json!("delta-pw");
            json["inputs"].as_array_mut().expect("inputs").insert(0, added);
        })
        .await;
        assert_eq!(
            raw_input_passwords(&text),
            [
                ("delta".to_string(), "delta-pw".to_string()),
                ("alpha".to_string(), "${env:TPXR_A}".to_string()),
                ("beta".to_string(), "${env:TPXR_B}".to_string()),
                ("gamma".to_string(), "${env:TPXR_G}".to_string()),
            ]
        );

        let rename_dir = tempdir().expect("temp dir");
        let text = save_ui_sources(rename_dir.path(), &three_input_yaml("TPXR"), |json| {
            json["inputs"][1]["name"] = serde_json::json!("beta2");
        })
        .await;
        assert_eq!(
            raw_input_passwords(&text),
            [
                ("alpha".to_string(), "${env:TPXR_A}".to_string()),
                ("beta2".to_string(), "${env:TPXR_B}".to_string()),
                ("gamma".to_string(), "${env:TPXR_G}".to_string()),
            ]
        );
        for name in ["TPXR_A", "TPXR_B", "TPXR_G"] {
            std::env::remove_var(name);
        }
    }

    #[tokio::test]
    async fn two_inputs_with_the_same_password_keep_their_own_references() {
        std::env::set_var("TPXQ_A", "shared-pw-1");
        std::env::set_var("TPXQ_B", "shared-pw-1");
        let yaml = "inputs:\n  - name: one\n    type: xtream\n    url: https://one.example/1.m3u\n    password: ${env:TPXQ_A}\n  - name: two\n    type: xtream\n    url: https://two.example/2.m3u\n    password: ${env:TPXQ_B}\nsources: []\n";
        let dir = tempdir().expect("temp dir");
        let text = save_ui_sources(dir.path(), yaml, |json| {
            let inputs = json["inputs"].as_array().expect("inputs").clone();
            json["inputs"] = serde_json::json!([inputs[1], inputs[0]]);
        })
        .await;
        assert_eq!(
            raw_input_passwords(&text),
            [("two".to_string(), "${env:TPXQ_B}".to_string()), ("one".to_string(), "${env:TPXQ_A}".to_string())]
        );
        std::env::remove_var("TPXQ_A");
        std::env::remove_var("TPXQ_B");
    }

    #[tokio::test]
    async fn a_plugin_style_save_keeps_the_references_of_the_rest_of_the_file() {
        std::env::set_var("TPXP_WEB_SECRET", "web-secret-value-9");
        std::env::set_var("TPXP_REPO_URL", "https://repo.example/m.json");
        std::env::set_var("TPXP_TOKEN", "plugin-token-9");
        let dir = tempdir().expect("temp dir");
        let file = dir.path().join("config.yml");
        let yaml = "api:\n  host: 127.0.0.1\n  port: ${env:TPXP_PORT}\nweb_ui:\n  auth:\n    issuer: test\n    secret: ${env:TPXP_WEB_SECRET}\nplugins:\n  repositories:\n    - id: first\n      name: First\n      url: ${env:TPXP_REPO_URL}\n  plugins:\n    - id: demo\n      settings:\n        token: ${env:TPXP_TOKEN}\n";
        tokio::fs::write(&file, yaml).await.expect("write config");
        std::env::set_var("TPXP_PORT", "18974");
        let mut wanted = super::read_config_file(file.to_str().expect("utf-8"), true, false).expect("resolved read");
        wanted.plugins.as_mut().expect("plugins").plugins[0]
            .settings
            .insert("endpoint".to_string(), serde_json::json!("https://new.example"));
        super::save_main_config(
            file.to_str().expect("utf-8"),
            dir.path().join("backup").to_str().expect("utf-8"),
            &wanted,
        )
        .await
        .expect("plugin style save");
        let text = tokio::fs::read_to_string(&file).await.expect("read config");
        for reference in ["TPXP_PORT", "TPXP_WEB_SECRET", "TPXP_REPO_URL", "TPXP_TOKEN"] {
            assert!(text.contains(&format!("${{env:{reference}}}")), "reference {reference} lost: {text}");
        }
        assert!(!text.contains("web-secret-value-9"), "resolved secret written: {text}");
        assert!(!text.contains("plugin-token-9"), "resolved plugin token written: {text}");
        for name in ["TPXP_WEB_SECRET", "TPXP_REPO_URL", "TPXP_TOKEN", "TPXP_PORT"] {
            std::env::remove_var(name);
        }
    }

    #[test]
    fn a_typed_port_reference_does_not_resolve_plugin_secrets_in_the_written_read() {
        std::env::set_var("TPQ1_PORT", "18991");
        std::env::set_var("TPQ1_TOKEN", "plugin-token-q1");
        std::env::set_var("TPQ1_REPO", "https://repo.example/secret-repo.json");
        let dir = tempdir().expect("temp dir");
        let file = dir.path().join("config.yml");
        let yaml = "api:\n  host: 127.0.0.1\n  port: ${env:TPQ1_PORT}\nplugins:\n  repositories:\n    - id: first\n      name: First\n      url: ${env:TPQ1_REPO}\n  plugins:\n    - id: demo\n      settings:\n        token: ${env:TPQ1_TOKEN}\n";
        std::fs::write(&file, yaml).expect("write config");
        let dto = super::read_config_file_with_written_sections(file.to_str().expect("utf-8")).expect("written read");
        assert_eq!(dto.api.port, 18991);
        let plugins = dto.plugins.expect("plugins");
        assert_eq!(plugins.plugins[0].settings["token"], serde_json::json!("${env:TPQ1_TOKEN}"));
        assert_eq!(plugins.repositories[0].url, "${env:TPQ1_REPO}");
        for name in ["TPQ1_PORT", "TPQ1_TOKEN", "TPQ1_REPO"] {
            std::env::remove_var(name);
        }
    }

    #[tokio::test]
    async fn a_typed_max_connections_reference_does_not_break_the_written_sources_read() {
        std::env::set_var("TPQ2_MAX", "3");
        std::env::set_var("TPQ2_SIGN", "signing-secret-q2");
        std::env::set_var("TPQ2_TOKEN", "plugin-cfg-token-q2");
        let dir = tempdir().expect("temp dir");
        let file = dir.path().join("source.yml");
        let yaml = "inputs:\n  - name: alpha\n    type: xtream\n    url: https://alpha.example/x\n    max_connections: ${env:TPQ2_MAX}\n    plugin: demo-plugin\n    plugin_config:\n      token: ${env:TPQ2_TOKEN}\n    options:\n      redirect_signing:\n        secret: ${env:TPQ2_SIGN}\nsources: []\n";
        tokio::fs::write(&file, yaml).await.expect("write sources");
        let dto = super::read_sources_file_with_written_sections(&file).expect("written sources read");
        assert_eq!(dto.inputs[0].max_connections, 3);
        assert_eq!(dto.inputs[0].plugin_config["token"], serde_json::json!("${env:TPQ2_TOKEN}"));
        let signing = dto.inputs[0].options.as_ref().expect("options").redirect_signing.as_ref().expect("signing");
        assert_eq!(signing.secret, "${env:TPQ2_SIGN}");
        for name in ["TPQ2_MAX", "TPQ2_SIGN", "TPQ2_TOKEN"] {
            std::env::remove_var(name);
        }
    }

    #[tokio::test]
    async fn a_reference_skipped_at_its_default_stays_in_the_file() {
        std::env::set_var("TPQ3_BOOL", "false");
        let dir = tempdir().expect("temp dir");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: /tmp/tpq3-storage\nprocess_parallel: ${env:TPQ3_BOOL}\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n";
        let text = save_ui_config(dir.path(), yaml, |json| {
            json["reverse_proxy"]["geoip"]["enabled"] = serde_json::json!(true);
        })
        .await;
        assert!(text.contains("${env:TPQ3_BOOL}"), "reference lost: {text}");
        std::env::remove_var("TPQ3_BOOL");
    }

    #[tokio::test]
    async fn a_renamed_quota_key_moves_its_reference_next_to_an_equal_value() {
        std::env::set_var("TPQ4_QUOTA", "1GiB");
        let dir = tempdir().expect("temp dir");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: /tmp/tpq4-storage\nvideo:\n  recording:\n    quota:\n      default_private_bytes: ${env:TPQ4_QUOTA}\n      shared: \"1GiB\"\n";
        let text = save_ui_config(dir.path(), yaml, |json| {
            json["process_parallel"] = serde_json::json!(true);
        })
        .await;
        assert!(!text.contains("default_private_bytes"), "old key written: {text}");
        let written: serde_json::Value = shared::utils::yaml_from_str(&text).expect("parse written config");
        assert_eq!(written["video"]["recording"]["quota"]["default_private"], serde_json::json!("${env:TPQ4_QUOTA}"));
        std::env::remove_var("TPQ4_QUOTA");
    }

    #[tokio::test]
    async fn a_deleted_field_does_not_come_back_with_its_reference() {
        std::env::set_var("TPQ5_DIR", "/tmp/tpq5-storage");
        let dir = tempdir().expect("temp dir");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: ${env:TPQ5_DIR}\n";
        let text = save_ui_config(dir.path(), yaml, |json| {
            json["storage_dir"] = serde_json::Value::Null;
        })
        .await;
        assert!(!text.contains("TPQ5_DIR"), "deleted reference written back: {text}");
        std::env::remove_var("TPQ5_DIR");
    }

    #[tokio::test]
    async fn a_new_reference_loads_as_its_resolved_value_for_special_values() {
        for (name, value) in
            [("TPQ8_HASH", "secret #1"), ("TPQ8_COLON", "k: v"), ("TPQ8_QUOTE", "a\"b"), ("TPQ8_BACKSLASH", "a\\b")]
        {
            std::env::set_var(name, value);
            let dir = tempdir().expect("temp dir");
            let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: /tmp/tpq8-storage\nmessaging:\n  telegram:\n    bot_token: old-token-8\n    chat_ids: [\"1\"]\n";
            let reference = format!("${{env:{name}}}");
            let text = save_ui_config(dir.path(), yaml, |json| {
                json["messaging"]["telegram"]["bot_token"] = serde_json::json!(reference);
            })
            .await;
            let reread = super::read_config_file(dir.path().join("config.yml").to_str().expect("utf-8"), true, false)
                .expect("reread");
            assert_eq!(
                reread.messaging.expect("messaging").telegram.expect("telegram").bot_token,
                value,
                "written config loads as another value: {text}"
            );
            std::env::remove_var(name);
        }
    }

    #[tokio::test]
    async fn a_plugin_style_save_with_a_written_reference_loads_as_its_value() {
        std::env::set_var("TPQ9_TOKEN", "k: v");
        let dir = tempdir().expect("temp dir");
        let file = dir.path().join("config.yml");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: /tmp/tpq9-storage\nplugins:\n  plugins:\n    - id: demo\n      settings:\n        token: \"${env:TPQ9_TOKEN}\"\n";
        tokio::fs::write(&file, yaml).await.expect("write config");
        let mut wanted =
            super::read_config_file_with_written_sections(file.to_str().expect("utf-8")).expect("written read");
        wanted.plugins.as_mut().expect("plugins").plugins[0]
            .settings
            .insert("endpoint".to_string(), serde_json::json!("https://new.example"));
        super::save_main_config(
            file.to_str().expect("utf-8"),
            dir.path().join("backup").to_str().expect("utf-8"),
            &wanted,
        )
        .await
        .expect("plugin style save");
        let text = tokio::fs::read_to_string(&file).await.expect("read config");
        assert!(text.contains("${env:TPQ9_TOKEN}"), "reference lost: {text}");
        let reread = super::read_config_file(file.to_str().expect("utf-8"), true, false).expect("reread");
        let settings = &reread.plugins.expect("plugins").plugins[0].settings;
        assert_eq!(settings["token"], serde_json::json!("k: v"), "{text}");
        std::env::remove_var("TPQ9_TOKEN");
    }

    #[test]
    fn a_list_entry_with_only_its_case_changed_is_written_as_entered() {
        std::env::set_var("TPQ10_COUNTRY", "de");
        let mut raw = serde_json::json!(["${env:TPQ10_COUNTRY}"]);
        super::mark_env_scalars(&mut raw, &serde_json::json!(["de"]), "");
        let mut target = serde_json::json!(["DE"]);
        let wanted = target.clone();
        super::keep_env_references(&mut target, &raw, &serde_json::json!(["de"]), &wanted, &[]);
        assert_eq!(target, serde_json::json!(["DE"]));
        std::env::remove_var("TPQ10_COUNTRY");
    }

    #[tokio::test]
    async fn a_config_list_entry_with_only_its_case_changed_is_written_as_entered() {
        std::env::set_var("TPQ11_PROVIDER", "MixedCase");
        let dir = tempdir().expect("temp dir");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: /tmp/tpq11-storage\nproxies:\n  - name: vpn\n    url: http://proxy.example:8080\n    providers: [\"${env:TPQ11_PROVIDER}\"]\n";
        let text = save_ui_config(dir.path(), yaml, |json| {
            json["proxies"][0]["providers"][0] = serde_json::json!("mixedcase");
        })
        .await;
        assert!(text.contains("mixedcase"), "entered case lost: {text}");
        assert!(!text.contains("TPQ11_PROVIDER"), "reference kept for a changed value: {text}");
        std::env::remove_var("TPQ11_PROVIDER");
    }

    #[tokio::test]
    async fn deleted_web_ui_auth_stays_deleted_while_web_ui_is_disabled() {
        std::env::set_var("TPQ12_SECRET", "web-secret-q12");
        let dir = tempdir().expect("temp dir");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: /tmp/tpq12-storage\nweb_ui:\n  enabled: false\n  auth:\n    issuer: tpq12-issuer\n    secret: ${env:TPQ12_SECRET}\n";
        let text = save_ui_config(dir.path(), yaml, |json| {
            json["web_ui"]["auth"] = serde_json::Value::Null;
        })
        .await;
        assert!(!text.contains("tpq12-issuer"), "deleted auth written back: {text}");
        assert!(!text.contains("TPQ12_SECRET"), "deleted auth reference written back: {text}");
        std::env::remove_var("TPQ12_SECRET");
    }

    #[tokio::test]
    async fn a_sources_save_prepares_with_the_templates_of_the_template_file() {
        use std::sync::Arc;

        std::env::set_var("TPQ13_A", "alpha-pass-13");
        std::env::set_var("TPQ13_B", "beta-pass-13");
        let dir = tempdir().expect("temp dir");
        let template_file = dir.path().join("template.yml");
        let sources_file = dir.path().join("source.yml");
        tokio::fs::write(&template_file, "templates:\n  - name: prov_group\n    value: 'prov.example'\n")
            .await
            .expect("write template.yml");
        let yaml = "inputs:\n  - name: alpha\n    type: m3u\n    url: http://alpha.example/a.m3u\n    password: ${env:TPQ13_A}\n    options:\n      resolve_filter: 'Group = \"!prov_group!\"'\n  - name: \" beta \"\n    type: m3u\n    url: http://beta.example/b.m3u\n    password: ${env:TPQ13_B}\nsources: []\n";
        tokio::fs::write(&sources_file, yaml).await.expect("write source.yml");
        let app_config = Arc::new(test_app_config_with_proxy(&dir.path().join("api-proxy.yml")));
        let mut paths = app_config.paths.load_full().as_ref().clone();
        paths.config_path = dir.path().to_string_lossy().into_owned();
        paths.sources_file_path = sources_file.to_string_lossy().into_owned();
        paths.template_file_path = Some(template_file.to_string_lossy().into_owned());
        paths.mapping_file_path = None;
        app_config.paths.store(Arc::new(paths));

        let resolved_text = resolve_env_var(yaml);
        let mut doc: SourcesConfigDto = shared::utils::yaml_from_reader(resolved_text.as_bytes()).expect("parse doc");
        let bundle = super::read_templates(Some(template_file.to_str().expect("utf-8")), true, None, None)
            .expect("read templates");
        doc.prepare(false, None, bundle.prepared.as_deref()).expect("prepare doc");
        super::replace_source_config_from_user_edit(&app_config, None, doc).await.expect("save sources");

        let text = tokio::fs::read_to_string(&sources_file).await.expect("read sources");
        assert!(text.contains("${env:TPQ13_A}"), "alpha reference lost: {text}");
        assert!(text.contains("${env:TPQ13_B}"), "beta reference lost: {text}");
        assert!(!text.contains("alpha-pass-13"), "resolved password written: {text}");
        assert!(!text.contains("beta-pass-13"), "resolved password written: {text}");
        std::env::remove_var("TPQ13_A");
        std::env::remove_var("TPQ13_B");
    }

    fn insert_path(value: &mut serde_json::Value, path: &[&str], leaf: serde_json::Value) {
        match path.first() {
            None => *value = leaf,
            Some(part) if *part == "*" => {
                if !value.is_array() {
                    *value = serde_json::json!([]);
                }
                let items = value.as_array_mut().expect("array");
                if items.is_empty() {
                    items.push(serde_json::json!({}));
                }
                insert_path(&mut items[0], &path[1..], leaf);
            }
            Some(part) => {
                if !value.is_object() {
                    *value = serde_json::json!({});
                }
                let fields = value.as_object_mut().expect("object");
                let child = fields.entry((*part).to_string()).or_insert_with(|| serde_json::json!({}));
                insert_path(child, &path[1..], leaf);
            }
        }
    }

    fn get_leaf<'a>(value: &'a serde_json::Value, path: &[&str]) -> Option<&'a serde_json::Value> {
        match path.first() {
            None => Some(value),
            Some(part) if *part == "*" => {
                value.as_array().and_then(|items| items.first()).and_then(|item| get_leaf(item, &path[1..]))
            }
            Some(part) => value.get(*part).and_then(|child| get_leaf(child, &path[1..])),
        }
    }

    #[test]
    fn every_rename_entry_moves_its_reference_when_unchanged_and_drops_it_when_changed() {
        assert_eq!(crate::env_references::ENV_RENAMES.len(), 25);
        for (from, to) in crate::env_references::ENV_RENAMES {
            let build = |wanted_leaf: &str| {
                let mut raw = serde_json::Value::Null;
                let mut resolved = serde_json::Value::Null;
                let mut wanted = serde_json::Value::Null;
                insert_path(&mut raw, from, serde_json::json!("${env:TPQ_RENAME}"));
                insert_path(&mut resolved, to, serde_json::json!("resolved-value"));
                insert_path(&mut wanted, to, serde_json::json!(wanted_leaf));
                (raw, resolved, wanted)
            };
            let (raw, resolved, wanted) = build("resolved-value");
            let mut target = wanted.clone();
            super::keep_env_references(&mut target, &raw, &resolved, &wanted, &[]);
            assert_eq!(
                get_leaf(&target, to),
                Some(&serde_json::json!("${env:TPQ_RENAME}")),
                "rename {from:?} did not move its reference"
            );
            let (raw, resolved, wanted) = build("changed-value");
            let mut target = wanted.clone();
            super::keep_env_references(&mut target, &raw, &resolved, &wanted, &[]);
            assert_eq!(
                get_leaf(&target, to),
                Some(&serde_json::json!("changed-value")),
                "rename {from:?} kept its reference for a changed value"
            );
        }
    }

    #[test]
    fn the_rename_map_paths_match_the_dtos() {
        let config_yaml = r#"api:
  host: 127.0.0.1
  port: 8901
working_dir: /tmp/tpq-map-storage
custom_stream_response_path: /tmp/tpq-map-resp
custom_stream_response_timeout_secs: 41
custom_stream_response_enabled: false
custom_stream_response_error_status: 418
interner_gc_interval_secs: 43
interner_gc_min_pool_size: 44
reverse_proxy:
  rewrite_secret: 00112233445566778899aabbccddeeff
  cache:
    dir: /tmp/tpq-map-cache
library:
  supported_extensions: ["mkv", "mp4"]
video:
  recording:
    quota:
      default_private_bytes: "1GiB"
      per_user_bytes:
        "api:alice": "3GiB"
      shared_bytes: "2GiB"
schedules:
  - schedule: "0 0 * * * * *"
    task_type: library_scan
"#;
        let config: shared::model::ConfigDto =
            shared::utils::yaml_from_reader(config_yaml.as_bytes()).expect("parse config");
        let config_json = serde_json::to_value(&config).expect("to json");
        assert_eq!(config_json["storage_dir"], "/tmp/tpq-map-storage");
        assert_eq!(config_json["custom_stream_response"]["path"], "/tmp/tpq-map-resp");
        assert_eq!(config_json["custom_stream_response"]["timeout_secs"], 41);
        assert_eq!(config_json["custom_stream_response"]["enabled"], false);
        assert_eq!(config_json["custom_stream_response"]["error_status"], 418);
        assert_eq!(config_json["interner_gc"]["interval_secs"], 43);
        assert_eq!(config_json["interner_gc"]["min_pool_size"], 44);
        assert_eq!(config_json["reverse_proxy"]["cache"]["directory"], "/tmp/tpq-map-cache");
        assert_eq!(config_json["library"]["supported_vod_extensions"], serde_json::json!(["mkv", "mp4"]));
        assert_eq!(config_json["video"]["recording"]["quota"]["default_private"], "1GiB");
        assert_eq!(config_json["video"]["recording"]["quota"]["per_user"], serde_json::json!({"api:alice": "3GiB"}));
        assert_eq!(config_json["video"]["recording"]["quota"]["shared"], "2GiB");
        assert_eq!(config_json["schedules"][0]["type"], "LibraryScan");

        let sources_yaml = r#"inputs:
  - name: alpha
    type: xtream
    url: https://alpha.example/x
    options:
      xtream_skip_live: true
      xtream_skip_vod: true
      xtream_skip_series: true
      resolve_live: true
      resolve_live_interval_hours: 7
  - name: beta
    type: xtream
    url: https://beta.example/x
    options:
      stalker_skip_live: true
      stalker_skip_vod: true
      stalker_skip_series: true
  - name: staged1
    type: staged
    staged:
      provider: alpha
sources:
  - inputs: ["alpha"]
    targets:
      - name: default
        output:
          - type: xtream
            trakt:
              api:
                key: trakt-key-marker
"#;
        let sources: SourcesConfigDto =
            shared::utils::yaml_from_reader(sources_yaml.as_bytes()).expect("parse sources");
        let sources_json = serde_json::to_value(&sources).expect("to json");
        assert_eq!(sources_json["inputs"][0]["options"]["skip_live"], true);
        assert_eq!(sources_json["inputs"][0]["options"]["skip_vod"], true);
        assert_eq!(sources_json["inputs"][0]["options"]["skip_series"], true);
        assert_eq!(sources_json["inputs"][0]["options"]["probe_live"], true);
        assert_eq!(sources_json["inputs"][0]["options"]["probe_live_interval_hours"], 7);
        assert_eq!(sources_json["inputs"][1]["options"]["skip_live"], true);
        assert_eq!(sources_json["inputs"][1]["options"]["skip_vod"], true);
        assert_eq!(sources_json["inputs"][1]["options"]["skip_series"], true);
        assert_eq!(sources_json["inputs"][2]["staged"]["for_input"], "alpha");
        assert_eq!(
            sources_json["sources"][0]["targets"][0]["output"][0]["trakt"]["api"]["api_key"],
            "trakt-key-marker"
        );
    }

    #[tokio::test]
    async fn a_typed_reference_in_a_new_field_is_written_quoted() {
        std::env::set_var("NEWREF_SECRET", "secret #1");
        let dir = tempdir().expect("temp dir");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: /tmp/newref-storage\n";
        let text = save_ui_config(dir.path(), yaml, |json| {
            json["messaging"] =
                serde_json::json!({"telegram": {"bot_token": "${env:NEWREF_SECRET}", "chat_ids": ["1"]}});
        })
        .await;
        let reread = super::read_config_file(dir.path().join("config.yml").to_str().expect("utf-8"), true, false)
            .expect("reread");
        assert_eq!(
            reread.messaging.expect("messaging").telegram.expect("telegram").bot_token,
            "secret #1",
            "written config loads as another value: {text}"
        );
        assert!(text.contains("${env:NEWREF_SECRET}"), "reference lost: {text}");
        std::env::remove_var("NEWREF_SECRET");
    }

    #[tokio::test]
    async fn a_typed_reference_on_first_save_is_written_quoted() {
        std::env::set_var("FIRSTREF_SECRET", "k: v");
        let dir = tempdir().expect("temp dir");
        let file = dir.path().join("config.yml");
        let mut wanted = shared::model::ConfigDto::default();
        wanted.api.host = "127.0.0.1".to_string();
        wanted.api.port = 8901;
        wanted.messaging = Some(shared::model::MessagingConfigDto {
            telegram: Some(shared::model::TelegramMessagingConfigDto {
                bot_token: "${env:FIRSTREF_SECRET}".to_string(),
                chat_ids: vec!["1".to_string()],
                ..Default::default()
            }),
            ..Default::default()
        });
        super::save_main_config(
            file.to_str().expect("utf-8"),
            dir.path().join("backup").to_str().expect("utf-8"),
            &wanted,
        )
        .await
        .expect("first save");
        let text = tokio::fs::read_to_string(&file).await.expect("read config");
        let reread = super::read_config_file(file.to_str().expect("utf-8"), true, false).expect("reread");
        assert_eq!(
            reread.messaging.expect("messaging").telegram.expect("telegram").bot_token,
            "k: v",
            "written config loads as another value: {text}"
        );
        assert!(text.contains("${env:FIRSTREF_SECRET}"), "reference lost: {text}");
        std::env::remove_var("FIRSTREF_SECRET");
    }

    #[tokio::test]
    async fn a_typed_reference_in_a_new_list_entry_is_written_quoted() {
        std::env::set_var("LISTREF_SECRET", "p#ss: word");
        let dir = tempdir().expect("temp dir");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: /tmp/listref-storage\n";
        let text = save_ui_config(dir.path(), yaml, |json| {
            json["proxies"] = serde_json::json!([{"name": "vpn", "url": "http://proxy.example:8080", "providers": ["${env:LISTREF_SECRET}"]}]);
        })
        .await;
        let reread = super::read_config_file(dir.path().join("config.yml").to_str().expect("utf-8"), true, false)
            .expect("reread");
        let proxies = reread.proxies.expect("proxies");
        assert_eq!(proxies[0].providers, vec!["p#ss: word".to_string()], "written config differs: {text}");
        assert!(text.contains("${env:LISTREF_SECRET}"), "reference lost: {text}");
        std::env::remove_var("LISTREF_SECRET");
    }

    #[test]
    fn written_read_resolves_a_plugin_update_policy_reference() {
        std::env::set_var("POLICY_REF", "pinned");
        std::env::set_var("POLICY_TOKEN", "token-value-pol");
        let dir = tempdir().expect("temp dir");
        let file = dir.path().join("config.yml");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nplugins:\n  plugins:\n    - id: demo\n      update_policy: ${env:POLICY_REF}\n      settings:\n        token: ${env:POLICY_TOKEN}\n";
        std::fs::write(&file, yaml).expect("write config");
        let dto = super::read_config_file_with_written_sections(file.to_str().expect("utf-8")).expect("written read");
        let plugins = dto.plugins.expect("plugins");
        assert_eq!(
            serde_json::to_value(plugins.plugins[0].update_policy).expect("policy"),
            serde_json::json!("pinned")
        );
        assert_eq!(plugins.plugins[0].settings["token"], serde_json::json!("${env:POLICY_TOKEN}"));
        std::env::remove_var("POLICY_REF");
        std::env::remove_var("POLICY_TOKEN");
    }

    #[test]
    fn written_read_keeps_a_typed_plugin_setting_reference_as_written() {
        std::env::set_var("PIN_REF", "123456");
        let dir = tempdir().expect("temp dir");
        let file = dir.path().join("config.yml");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nplugins:\n  plugins:\n    - id: demo\n      settings:\n        pin: ${env:PIN_REF}\n";
        std::fs::write(&file, yaml).expect("write config");
        let dto = super::read_config_file_with_written_sections(file.to_str().expect("utf-8")).expect("written read");
        let plugins = dto.plugins.expect("plugins");
        assert_eq!(plugins.plugins[0].settings["pin"], serde_json::json!("${env:PIN_REF}"));
        std::env::remove_var("PIN_REF");
    }

    #[tokio::test]
    async fn a_plugin_setting_list_reference_stays_on_save() {
        std::env::set_var("TAGS_REF", "[\"alpha\", \"beta\"]");
        let dir = tempdir().expect("temp dir");
        let file = dir.path().join("config.yml");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: /tmp/tagref-storage\nplugins:\n  plugins:\n    - id: demo\n      settings:\n        tags: ${env:TAGS_REF}\n        endpoint: https://old.example\n";
        tokio::fs::write(&file, yaml).await.expect("write config");
        let mut wanted =
            super::read_config_file_with_written_sections(file.to_str().expect("utf-8")).expect("written read");
        wanted.plugins.as_mut().expect("plugins").plugins[0]
            .settings
            .insert("endpoint".to_string(), serde_json::json!("https://new.example"));
        super::save_main_config(
            file.to_str().expect("utf-8"),
            dir.path().join("backup").to_str().expect("utf-8"),
            &wanted,
        )
        .await
        .expect("save");
        let text = tokio::fs::read_to_string(&file).await.expect("read config");
        assert!(text.contains("${env:TAGS_REF}"), "list reference lost: {text}");
        let reread = super::read_config_file(file.to_str().expect("utf-8"), true, false).expect("reread");
        assert_eq!(
            reread.plugins.expect("plugins").plugins[0].settings["tags"],
            serde_json::json!(["alpha", "beta"]),
            "{text}"
        );
        std::env::remove_var("TAGS_REF");
    }

    #[tokio::test]
    async fn a_block_scalar_reference_with_a_quote_survives_save() {
        std::env::set_var("BLOCK_REF", "a\"b");
        let dir = tempdir().expect("temp dir");
        let file = dir.path().join("config.yml");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: /tmp/blockref-storage\nplugins:\n  plugins:\n    - id: demo\n      settings:\n        token: |\n          ${env:BLOCK_REF}\n        endpoint: https://old.example\n";
        tokio::fs::write(&file, yaml).await.expect("write config");
        let mut wanted =
            super::read_config_file_with_written_sections(file.to_str().expect("utf-8")).expect("written read");
        wanted.plugins.as_mut().expect("plugins").plugins[0]
            .settings
            .insert("endpoint".to_string(), serde_json::json!("https://new.example"));
        super::save_main_config(
            file.to_str().expect("utf-8"),
            dir.path().join("backup").to_str().expect("utf-8"),
            &wanted,
        )
        .await
        .expect("save");
        let text = tokio::fs::read_to_string(&file).await.expect("read config");
        assert!(text.contains("${env:BLOCK_REF}"), "block reference lost: {text}");
        let reread = super::read_config_file(file.to_str().expect("utf-8"), true, false).expect("reread");
        let token = reread.plugins.expect("plugins").plugins[0].settings["token"].as_str().expect("token").to_string();
        assert_eq!(token.trim(), "a\"b", "{text}");
        std::env::remove_var("BLOCK_REF");
    }

    #[tokio::test]
    async fn a_curation_trakt_key_reference_moves_to_api_key() {
        std::env::set_var("TRAKT_REF", "trakt-key-value");
        let dir = tempdir().expect("temp dir");
        let yaml = "inputs:\n  - name: alpha\n    type: m3u\n    url: http://alpha.example/a.m3u\nsources:\n  - inputs: [alpha]\n    targets:\n      - name: default\n        curation:\n          trakt:\n            api:\n              key: ${env:TRAKT_REF}\n            lists:\n              - user: alice\n                list_slug: mine\n                content_type: both\n        output:\n          - type: m3u\n";
        let text = save_ui_sources(dir.path(), yaml, |json| {
            json["inputs"][0]["url"] = serde_json::json!("http://alpha.example/a.m3u");
        })
        .await;
        assert!(text.contains("${env:TRAKT_REF}"), "curation reference lost: {text}");
        assert!(!text.contains("trakt-key-value"), "resolved key written: {text}");
        let written: serde_json::Value = shared::utils::yaml_from_str(&text).expect("parse written sources");
        assert_eq!(
            written["sources"][0]["targets"][0]["curation"]["trakt"]["api"]["api_key"],
            serde_json::json!("${env:TRAKT_REF}"),
            "{text}"
        );
        std::env::remove_var("TRAKT_REF");
    }

    #[tokio::test]
    async fn a_blank_sources_file_is_an_empty_config() {
        let dir = tempdir().expect("temp dir");
        let file = dir.path().join("source.yml");
        tokio::fs::write(&file, "\n").await.expect("write blank sources");
        let parsed = super::parse_sources_file_from_path(&file, true).await.expect("blank parse");
        assert!(parsed.inputs.is_empty() && parsed.sources.is_empty(), "blank file not empty: {parsed:?}");
        let written = super::read_sources_file_with_written_sections(&file).expect("blank written read");
        assert!(written.inputs.is_empty() && written.sources.is_empty(), "blank written read not empty: {written:?}");
    }

    #[tokio::test]
    async fn an_api_proxy_list_entry_edited_is_written_as_entered() {
        std::env::set_var("APIPROXY_CC_REF", "DE");
        let dir = tempdir().expect("temp dir");
        let yaml = format!(
            "{ALICE_YAML}        network_access:\n          allowed_countries:\n            - ${{env:APIPROXY_CC_REF}}\n"
        );
        let (proxy_path, app_config) = seed_proxy_and_sources(dir.path(), &yaml).await;
        disable_auto_write(&app_config);
        let live = loaded_api_proxy(&app_config).await;
        let mut wanted = shared::model::ApiProxyConfigDto::from(&live);
        wanted.user[0].credentials[0].network_access.as_mut().expect("network access").allowed_countries =
            Some(vec!["AT".to_string()]);
        super::save_api_proxy_preserving_env(&proxy_path.to_string_lossy(), &dir.path().to_string_lossy(), &wanted)
            .await
            .expect("save");
        let text = tokio::fs::read_to_string(&proxy_path).await.expect("api-proxy.yml");
        assert!(!text.contains("APIPROXY_CC_REF"), "reference kept for an edited entry: {text}");
        let written: serde_json::Value = shared::utils::yaml_from_reader(text.as_bytes()).expect("parse written");
        assert_eq!(
            written["user"][0]["credentials"][0]["network_access"]["allowed_countries"],
            serde_json::json!(["AT"]),
            "{text}"
        );
        std::env::remove_var("APIPROXY_CC_REF");
    }

    #[tokio::test]
    async fn persist_single_template_keeps_outside_files_literal_and_loads_inside_templates_dir() {
        let dir = tempdir().expect("temp dir");
        let templates_dir = dir.path().join("messaging_templates");
        tokio::fs::create_dir_all(&templates_dir).await.expect("mkdir templates");
        let outside_file = dir.path().join("outside_secret.txt");
        tokio::fs::write(&outside_file, "SECRET_CONTENT").await.expect("write outside");
        let inside_file = templates_dir.join("custom.templ");
        tokio::fs::write(&inside_file, "INSIDE_BODY").await.expect("write inside");

        let outside_res = super::persist_single_template(
            "discord",
            Some("system.info"),
            outside_file.to_string_lossy().as_ref(),
            &templates_dir,
        )
        .await
        .expect("persist outside");
        let outside_url =
            url::Url::from_file_path(tokio::fs::canonicalize(&outside_file).await.unwrap()).unwrap().to_string();
        assert_ne!(outside_res, outside_url, "outside file must not be coerced to file:// URL");
        assert_eq!(outside_res, outside_file.to_string_lossy().as_ref());

        let inside_res = super::persist_single_template(
            "discord",
            Some("system.info"),
            inside_file.to_string_lossy().as_ref(),
            &templates_dir,
        )
        .await
        .expect("persist inside");
        let inside_url =
            url::Url::from_file_path(tokio::fs::canonicalize(&inside_file).await.unwrap()).unwrap().to_string();
        assert_eq!(inside_res, inside_url);
    }
}
