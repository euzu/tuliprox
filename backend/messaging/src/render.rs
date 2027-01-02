//! Template resolution, caching and rendering.
//!
//! `resolve_template` used to wrap every template string in an
//! `InputSource` and call `download_text_content` - once per message, per
//! channel. A `file://` template was re-read from disk and an `http://`
//! template re-fetched over the network for every notification, and an
//! *inline* Handlebars string was pushed through a download attempt too,
//! because nothing distinguished the three cases.
//!
//! This module classifies the source once, caches what it resolves, and
//! keeps the compiled Handlebars template so a render is not a re-parse.

use handlebars::{Context, Handlebars, Helper, HelperResult, Output, RenderContext};
use log::{debug, error, warn};
use serde::Deserialize;
use shared::{
    model::{notification::registry, InputFetchMethod, WatchChanges},
    utils::{human_readable_byte_size, Internable},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, RwLock},
    time::{Duration, Instant},
};
use tuliprox_core::{
    model::{AppConfig, InputSource, NotificationEvent},
    utils::{
        request::{download_text_content, get_local_file_content},
        resolve_contained_existing_file,
    },
};

/// How long a resolved remote template is trusted before revalidating.
const REMOTE_TTL: Duration = Duration::from_mins(5);

/// Where a configured template actually lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateSource {
    /// The config value *is* the template body.
    Inline,
    /// A local file, re-read when its mtime moves.
    File(String),
    /// A remote document, revalidated on a TTL.
    Url,
    /// A local path that is not loaded, so the value is sent as text.
    RefusedFile,
}

impl TemplateSource {
    /// Classify without touching the network; local `file://` templates are
    /// accepted only when they resolve inside `templates_dir`. A bare path of
    /// an existing file is reported as refused, it was never a template body.
    #[must_use]
    pub fn classify(template: &str, templates_dir: &Path) -> Self {
        let trimmed = template.trim_start();
        if trimmed.starts_with("file://") {
            if let Some(canonical_path) = resolve_allowed_template_file(trimmed, templates_dir) {
                return Self::File(canonical_path.to_string_lossy().into_owned());
            }
            return Self::RefusedFile;
        }
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            return Self::Url;
        }
        let path = Path::new(trimmed);
        if path.is_file() || (!path.is_absolute() && templates_dir.join(path).is_file()) {
            return Self::RefusedFile;
        }
        Self::Inline
    }
}

fn resolve_allowed_template_file(file_url: &str, templates_dir: &Path) -> Option<PathBuf> {
    let parsed = url::Url::parse(file_url).ok()?;
    if parsed.scheme() != "file" {
        return None;
    }
    let candidate = parsed.to_file_path().ok()?;
    resolve_contained_existing_file(&candidate, templates_dir)
}

#[derive(Debug)]
struct CacheEntry {
    body: Arc<str>,
    fetched_at: Instant,
    /// File mtime at fetch time, so a local edit is picked up immediately
    /// rather than after the TTL.
    mtime: Option<std::time::SystemTime>,
}

/// Resolved template bodies, keyed by the raw config value.
static CACHE: LazyLock<RwLock<HashMap<String, CacheEntry>>> = LazyLock::new(|| RwLock::new(HashMap::new()));

/// Compiled templates, keyed by the raw config value.
static REGISTRY: LazyLock<RwLock<Handlebars<'static>>> = LazyLock::new(|| RwLock::new(new_handlebars()));

fn new_handlebars() -> Handlebars<'static> {
    let mut h = Handlebars::new();
    h.register_helper("json_escape", Box::new(json_escape_helper));
    h.register_helper("bytes", Box::new(bytes_helper));
    h.register_helper("round", Box::new(round_helper));
    h
}

/// `{{json_escape name}}` escapes a string for use inside a JSON string literal.
fn json_escape_helper(
    h: &Helper,
    _: &Handlebars,
    _: &Context,
    _: &mut RenderContext,
    out: &mut dyn Output,
) -> HelperResult {
    let param = h.param(0).and_then(|v| v.value().as_str()).unwrap_or("");
    let escaped = serde_json::to_string(param).unwrap_or_default();
    if escaped.len() >= 2 {
        out.write(&escaped[1..escaped.len() - 1])?;
    }
    Ok(())
}

/// `{{bytes disk.free_bytes}}` renders a byte count as `12.34 GB`.
///
/// Lenient on purpose: a missing or non-numeric value renders empty instead
/// of failing, because `validate` renders every template against an empty
/// context.
fn bytes_helper(h: &Helper, _: &Handlebars, _: &Context, _: &mut RenderContext, out: &mut dyn Output) -> HelperResult {
    if let Some(bytes) = h.param(0).and_then(|v| v.value().as_u64()) {
        out.write(&human_readable_byte_size(bytes))?;
    }
    Ok(())
}

/// `{{round disk.percent}}` renders `95`; `{{round disk.percent decimals=1}}` renders `95.3`.
///
/// Halves round away from zero (`2.5` -> `3`), unlike `format!`, which
/// rounds them to even. Lenient like `bytes`: a missing or non-numeric
/// value renders empty, and a non-numeric `decimals` counts as `0`.
fn round_helper(h: &Helper, _: &Handlebars, _: &Context, _: &mut RenderContext, out: &mut dyn Output) -> HelperResult {
    if let Some(value) = h.param(0).and_then(|v| v.value().as_f64()) {
        let decimals = h.hash_get("decimals").and_then(|v| v.value().as_u64()).unwrap_or(0).min(10);
        let factor = 10f64.powi(i32::try_from(decimals).unwrap_or(0));
        // `+ 0.0` turns a rounded `-0` into `0`.
        let rounded = (value * factor).round() / factor + 0.0;
        out.write(&format!("{rounded:.prec$}", prec = usize::try_from(decimals).unwrap_or(0)))?;
    }
    Ok(())
}

/// Drop every cached body and compiled template.
///
/// Called on config reload so an edited template takes effect without a
/// restart.
pub fn invalidate_cache() {
    if let Ok(mut cache) = CACHE.write() {
        cache.clear();
    }
    if let Ok(mut registry) = REGISTRY.write() {
        *registry = new_handlebars();
    }
}

fn file_mtime(path: &str) -> Option<std::time::SystemTime> { std::fs::metadata(path).ok()?.modified().ok() }

/// Resolve a template value to its body, using the cache where possible.
async fn resolve(app_config: &Arc<AppConfig>, client: &reqwest::Client, template: &str) -> Arc<str> {
    let templates_dir = {
        let paths = app_config.paths.load();
        PathBuf::from(&paths.config_path).join("messaging_templates")
    };
    let source = TemplateSource::classify(template, &templates_dir);
    let current_mtime = match &source {
        // Nothing to fetch. This is the case the old code paid a download
        // attempt for.
        TemplateSource::Inline => return Arc::from(template),
        TemplateSource::RefusedFile => {
            warn!(
                "Messaging template '{template}' is sent as text: only file:// URLs of files in {} are loaded",
                templates_dir.display()
            );
            return Arc::from(template);
        }
        TemplateSource::File(path) => file_mtime(path),
        TemplateSource::Url => None,
    };

    if let Ok(cache) = CACHE.read() {
        if let Some(entry) = cache.get(template) {
            let fresh = match &source {
                // A local edit wins over the TTL.
                TemplateSource::File(_) => entry.mtime == current_mtime,
                _ => entry.fetched_at.elapsed() < REMOTE_TTL,
            };
            if fresh {
                return Arc::clone(&entry.body);
            }
        }
    }

    let fetched = if let TemplateSource::File(path) = &source {
        get_local_file_content(Path::new(path)).await
    } else {
        let input_source = InputSource {
            name: "Template".intern(),
            url: template.to_string(),
            provider: None,
            username: None,
            password: None,
            method: InputFetchMethod::GET,
            headers: HashMap::default(),
            route: tuliprox_core::model::InputRoute::default(),
        };
        download_text_content(app_config, client, &input_source, None, None, false).await.map(|(content, _)| content)
    };
    match fetched {
        Ok(content) => {
            let body: Arc<str> = Arc::from(content.as_str());
            if let Ok(mut cache) = CACHE.write() {
                cache.insert(
                    template.to_string(),
                    CacheEntry { body: Arc::clone(&body), fetched_at: Instant::now(), mtime: current_mtime },
                );
            }
            body
        }
        Err(err) => {
            // Serve a stale body rather than silently degrading to the
            // built-in text: the operator configured a template for a
            // reason, and a template host blip should not change what the
            // notification looks like.
            if let Ok(cache) = CACHE.read() {
                if let Some(entry) = cache.get(template) {
                    warn!("Template {template} could not be refreshed ({err}); serving the cached copy");
                    return Arc::clone(&entry.body);
                }
            }
            error!("Template {template} could not be resolved: {err}");
            Arc::from(template)
        }
    }
}

/// Render `event` through `template`, or `None` when the template is
/// unusable.
///
/// A `None` return means the caller falls back to `event.body`, which is
/// always populated.
pub async fn render(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    template: &str,
    event: &NotificationEvent,
) -> Option<String> {
    let body = resolve(app_config, client, template).await;
    let data = context_for(event);
    render_cached(template, &body, &data)
}

/// Render against the compiled-template registry, compiling on first use.
fn render_cached(key: &str, body: &str, data: &serde_json::Value) -> Option<String> {
    // Fast path: already compiled.
    if let Ok(registry) = REGISTRY.read() {
        if registry.has_template(key) {
            return match registry.render(key, data) {
                Ok(rendered) => Some(rendered),
                Err(err) => {
                    error!("Template {key} failed to render: {err}");
                    None
                }
            };
        }
    }
    let mut registry = REGISTRY.write().ok()?;
    if !registry.has_template(key) {
        if let Err(err) = registry.register_template_string(key, body) {
            error!("Template {key} failed to compile: {err}");
            return None;
        }
        debug!("Compiled notification template {key}");
    }
    match registry.render(key, data) {
        Ok(rendered) => Some(rendered),
        Err(err) => {
            error!("Template {key} failed to render: {err}");
            None
        }
    }
}

/// Compile-check a template body without sending anything.
///
/// Config validation calls this so a malformed template is an error the
/// operator sees at load, not a per-send `error!` with a silent fallback
/// that looks plausible.
pub fn validate(body: &str) -> Result<(), String> {
    new_handlebars().render_template(body, &serde_json::json!({})).map(|_| ()).map_err(|err| err.to_string())
}

/// The data a template sees.
///
/// Carries the new uniform `event.*` shape *and* every legacy top-level
/// key, so templates written against `{{kind}}`, `{{message}}`,
/// `{{stats}}`, `{{processing.errors}}`, `{{disk.percent}}` and the
/// flattened first-input fields keep rendering identically.
#[must_use]
pub fn context_for(event: &NotificationEvent) -> serde_json::Value {
    let mut root = serde_json::Map::new();

    root.insert("event".to_string(), serde_json::to_value(event).unwrap_or(serde_json::Value::Null));
    root.insert("timestamp".to_string(), event.timestamp_rfc3339().into());
    root.insert("kind".to_string(), legacy_kind_label(event).into());
    root.insert("severity".to_string(), event.severity.wire_name().into());
    root.insert("title".to_string(), event.title.clone().into());
    root.insert("body".to_string(), event.body.clone().into());

    let fields = &event.fields;
    match event.id {
        id if id == registry::SYSTEM_INFO || id == registry::SYSTEM_ERROR => {
            root.insert("message".to_string(), fields.clone());
        }
        id if id == registry::PLAYLIST_WATCH_CHANGED => {
            // Templates get the grouped views. The event only carries JSON
            // fields (it may come back from the outbox), so decode them in
            // place; a payload that does not decode still renders as is.
            let watch = WatchChanges::deserialize(fields)
                .ok()
                .and_then(|changes| serde_json::to_value(changes.template_view()).ok())
                .unwrap_or_else(|| fields.clone());
            root.insert("watch".to_string(), watch);
        }
        id if id == registry::PLAYLIST_UPDATE_COMPLETED || id == registry::PLAYLIST_UPDATE_FAILED => {
            root.insert("processing".to_string(), fields.clone());
            if let Some(stats) = fields.get("stats") {
                root.insert("stats".to_string(), stats.clone());
                // The legacy context flattened the first input's stats to the
                // root so short templates could say `{{name}}`/`{{took}}`.
                if let Some(first_input) = stats.get(0).and_then(|s| s.get("inputs")).and_then(|i| i.get(0)) {
                    if let Some(map) = first_input.as_object() {
                        for (key, value) in map {
                            root.entry(key.clone()).or_insert_with(|| value.clone());
                        }
                    }
                }
            }
            if let Some(errors) = fields.get("errors") {
                root.insert("message".to_string(), errors.clone());
            }
        }
        id if id == registry::SYSTEM_DISK_ALERT => {
            root.insert("disk".to_string(), fields.clone());
        }
        id if id == registry::RECORDING_STARTED
            || id == registry::RECORDING_COMPLETED
            || id == registry::RECORDING_FAILED =>
        {
            root.insert("recording".to_string(), fields.clone());
            root.insert("message".to_string(), event.title.clone().into());
        }
        id if id == registry::ACCOUNT_EXPIRY_SUMMARY => {
            for key in ["providers", "users", "total"] {
                if let Some(value) = fields.get(key) {
                    root.insert(key.to_string(), value.clone());
                }
            }
        }
        _ => {}
    }
    serde_json::Value::Object(root)
}

/// The legacy `{{kind}}` label.
///
/// Templates in the wild print this, and the documented examples assert on
/// values like `Info` and `Stats`, so it stays the old CamelCase name for
/// registered legacy ids and the dotted id for everything new.
fn legacy_kind_label(event: &NotificationEvent) -> String {
    let id = event.id;
    if id == registry::SYSTEM_INFO {
        "Info".to_string()
    } else if id == registry::SYSTEM_ERROR {
        "Error".to_string()
    } else if id == registry::PLAYLIST_UPDATE_COMPLETED {
        "Stats".to_string()
    } else if id == registry::PLAYLIST_UPDATE_FAILED {
        "Error".to_string()
    } else if id == registry::PLAYLIST_WATCH_CHANGED {
        "Watch".to_string()
    } else if id == registry::SYSTEM_DISK_ALERT {
        "DiskAlert".to_string()
    } else if id == registry::RECORDING_STARTED {
        "RecordingStarted".to_string()
    } else if id == registry::RECORDING_COMPLETED {
        "RecordingCompleted".to_string()
    } else if id == registry::RECORDING_FAILED {
        "RecordingFailed".to_string()
    } else {
        id.as_str().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{context_for, new_handlebars, validate, TemplateSource};
    use shared::model::{
        DiskAlert, DiskAlertLevel, InputStats, InputType, PlaylistStats, SourceStats, TargetStats, WatchChange,
        WatchGroupItems, WatchItems,
    };
    use tuliprox_core::model::{MessageContent, NotificationEvent, ProcessingStats, WatchChanges};

    fn stats_event() -> NotificationEvent {
        let input = InputStats {
            name: "Test Input".to_string(),
            input_type: InputType::M3u,
            error_count: 5,
            raw_stats: PlaylistStats { group_count: 100, channel_count: 1000 },
            processed_stats: PlaylistStats { group_count: 50, channel_count: 500 },
            secs_took: 125,
        };
        let content = MessageContent::ProcessingStats(ProcessingStats {
            stats: Some(vec![SourceStats { inputs: vec![input], targets: vec![TargetStats::success("Target 1")] }]),
            errors: Some("global error".to_string()),
        });
        NotificationEvent::from_content(&content)
    }

    #[test]
    fn inline_templates_are_not_fetched() {
        // The old code pushed every inline template through
        // `download_text_content` on every send.
        let dir = std::path::Path::new("messaging_templates");
        assert_eq!(TemplateSource::classify("Message: {{message}}", dir), TemplateSource::Inline);
        assert_eq!(TemplateSource::classify("  {\"content\": \"x\"}", dir), TemplateSource::Inline);
    }

    #[test]
    fn file_and_url_templates_are_classified() {
        let unique = format!("tuliprox-classify-{}", std::process::id());
        let root = std::env::temp_dir().join(unique);
        let templates_dir = root.join("messaging_templates");
        std::fs::create_dir_all(&templates_dir).expect("mkdir");
        let inside = templates_dir.join("a.templ");
        std::fs::write(&inside, "hi").expect("write");
        let outside = root.join("outside.templ");
        std::fs::write(&outside, "secret").expect("write");

        let inside_url = url::Url::from_file_path(&inside).expect("url").to_string();
        let outside_url = url::Url::from_file_path(&outside).expect("url").to_string();
        let canonical_inside = std::fs::canonicalize(&inside).expect("canon").to_string_lossy().into_owned();

        assert_eq!(TemplateSource::classify(&inside_url, &templates_dir), TemplateSource::File(canonical_inside));
        assert_eq!(TemplateSource::classify(&outside_url, &templates_dir), TemplateSource::RefusedFile);
        assert_eq!(TemplateSource::classify("https://example.test/a.templ", &templates_dir), TemplateSource::Url);
        assert_eq!(TemplateSource::classify("http://example.test/a.templ", &templates_dir), TemplateSource::Url);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_kind_labels_are_preserved() {
        // Templates in the wild print `{{kind}}` and the documented examples
        // assert on these exact strings.
        let info = NotificationEvent::from_content(&MessageContent::Info("hi".to_string()));
        assert_eq!(context_for(&info)["kind"], "Info");
        assert_eq!(context_for(&stats_event())["kind"], "Stats");
        let err = NotificationEvent::from_content(&MessageContent::ProcessingStats(ProcessingStats::new_error(
            "boom".to_string(),
        )));
        assert_eq!(context_for(&err)["kind"], "Error");
    }

    #[test]
    fn legacy_message_key_still_resolves_for_info() {
        let event = NotificationEvent::from_content(&MessageContent::Info("Hello World".to_string()));
        assert_eq!(context_for(&event)["message"], "Hello World");
    }

    #[test]
    fn legacy_processing_and_stats_keys_still_resolve() {
        let ctx = context_for(&stats_event());
        assert_eq!(ctx["processing"]["errors"], "global error");
        assert!(ctx["stats"].is_array(), "legacy `stats` key missing: {ctx}");
        // `{{message}}` carried the error string for a stats message.
        assert_eq!(ctx["message"], "global error");
    }

    #[test]
    fn first_input_stats_are_flattened_to_the_root() {
        // Legacy templates use bare `{{name}}` / `{{took}}` for the first
        // input without walking into `stats`.
        let ctx = context_for(&stats_event());
        assert_eq!(ctx["name"], "Test Input");
        assert!(ctx.get("took").is_some(), "flattened `took` missing: {ctx}");
    }

    #[test]
    fn flattened_fields_never_shadow_a_real_context_key() {
        // `stats` and `kind` must keep their meanings even though an input
        // payload could carry a same-named field.
        let ctx = context_for(&stats_event());
        assert!(ctx["stats"].is_array());
        assert_eq!(ctx["kind"], "Stats");
    }

    #[test]
    fn legacy_disk_key_still_resolves() {
        let event = NotificationEvent::from_content(&MessageContent::DiskAlert(DiskAlert {
            level: DiskAlertLevel::Critical,
            total_bytes: 1_000_000_000,
            free_bytes: 50_000_000,
            used_bytes: 950_000_000,
            percent: 95.0,
        }));
        let ctx = context_for(&event);
        assert_eq!(ctx["kind"], "DiskAlert");
        assert_eq!(ctx["disk"]["level"], "critical");
        assert_eq!(ctx["disk"]["percent"], 95.0);
    }

    #[test]
    fn bytes_and_round_helpers_format_disk_values() {
        let event = NotificationEvent::from_content(&MessageContent::DiskAlert(DiskAlert {
            level: DiskAlertLevel::Warn,
            total_bytes: 1_099_511_627_776,
            free_bytes: 53_687_091_200,
            used_bytes: 1_045_824_536_576,
            percent: 95.117_187_5,
        }));
        let template = "{{round disk.percent}}% · {{round disk.percent decimals=1}}% · {{bytes disk.free_bytes}} of {{bytes disk.total_bytes}}";
        let rendered = new_handlebars().render_template(template, &context_for(&event)).expect("render");
        assert_eq!(rendered, "95% · 95.1% · 50.00 GB of 1.00 TB");
    }

    #[test]
    fn bytes_and_round_helpers_pass_validation_against_empty_context() {
        // `validate` renders against `{}`; the helpers must not turn a valid
        // template into a config error.
        assert!(validate("{{round disk.percent decimals=1}} {{bytes disk.free_bytes}}").is_ok());
        let rendered = new_handlebars()
            .render_template("[{{round missing}}][{{bytes missing}}]", &serde_json::json!({}))
            .expect("render");
        assert_eq!(rendered, "[][]");
    }

    #[test]
    fn round_helper_rounds_halves_away_from_zero() {
        let render = |template: &str, value: f64| {
            new_handlebars().render_template(template, &serde_json::json!({ "v": value })).expect("render")
        };
        assert_eq!(render("{{round v}}", 0.5), "1");
        assert_eq!(render("{{round v}}", 2.5), "3");
        assert_eq!(render("{{round v}}", -0.4), "0");
        assert_eq!(render("{{round v decimals=1}}", 1.25), "1.3");
        assert_eq!(render("{{round v decimals=\"1\"}}", 1.25), "1");
    }

    fn watch_event() -> NotificationEvent {
        let items = |names: &[&str]| WatchItems::complete(names.iter().map(|n| std::sync::Arc::from(*n)).collect());
        NotificationEvent::from_content(&MessageContent::Watch(WatchChanges::new(
            "sports".to_string(),
            vec![
                WatchChange::GroupsAdded(items(&["Event Bundesliga"])),
                WatchChange::ChannelsAdded(WatchGroupItems { group: "DE Sport HD".into(), items: items(&["Sky 5"]) }),
            ],
        )))
    }

    #[test]
    fn watch_key_carries_grouped_views() {
        let ctx = context_for(&watch_event());
        assert_eq!(ctx["kind"], "Watch");
        assert_eq!(ctx["watch"]["target"], "sports");
        assert_eq!(ctx["watch"]["groups_added"]["items"][0], "Event Bundesliga");
        assert_eq!(ctx["watch"]["channels_added"][0]["group"], "DE Sport HD");
        assert!(ctx["watch"].get("groups_removed").is_none());
        assert_eq!(ctx["watch"]["changes"][0]["kind"], "groups_added");
    }

    #[test]
    fn the_feature_request_template_renders() {
        let template = "{{#if watch.groups_added}}New:{{#each watch.groups_added.items}} {{this}}{{/each}}{{/if}}\
                        {{#each watch.channels_added}}|{{group}}:{{#each items}} {{this}}{{/each}}{{/each}}";
        let rendered = new_handlebars().render_template(template, &context_for(&watch_event())).expect("render");
        assert_eq!(rendered, "New: Event Bundesliga|DE Sport HD: Sky 5");
    }

    #[test]
    fn the_raw_list_works_with_eq() {
        let template = "{{#each watch.changes}}{{#if (eq kind \"groups_added\")}}{{items.[0]}}{{/if}}{{/each}}";
        let rendered = new_handlebars().render_template(template, &context_for(&watch_event())).expect("render");
        assert_eq!(rendered, "Event Bundesliga");
    }

    #[test]
    fn undecodable_watch_fields_fall_back_to_raw() {
        let mut event = watch_event();
        event.fields = serde_json::json!({ "target": "old", "group": "G" });
        let ctx = context_for(&event);
        assert_eq!(ctx["watch"]["group"], "G");
    }

    #[test]
    fn the_new_event_shape_is_available_alongside_the_legacy_keys() {
        let ctx = context_for(&stats_event());
        assert_eq!(ctx["event"]["id"], "playlist.update.completed");
        assert_eq!(ctx["event"]["severity"], "info");
        assert!(ctx["event"]["title"].as_str().is_some_and(|t| !t.is_empty()));
        assert!(ctx["severity"].as_str().is_some());
    }

    #[test]
    fn validate_accepts_a_good_template_and_rejects_a_broken_one() {
        assert!(validate("Hello {{message}}").is_ok());
        // Unclosed block - this is exactly what used to fail silently at
        // send time and fall back to the built-in text.
        assert!(validate("{{#each stats}}oops").is_err());
    }

    struct TempDirGuard(std::path::PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    fn temp_config_dir(label: &str) -> TempDirGuard {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let dir = std::env::temp_dir().join(format!("tuliprox-{label}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(dir.join("messaging_templates")).expect("mkdir templates");
        TempDirGuard(dir)
    }

    fn app_config_in(dir: &std::path::Path) -> std::sync::Arc<tuliprox_core::model::AppConfig> {
        use arc_swap::{ArcSwap, ArcSwapOption};
        use shared::model::ConfigPaths;
        use std::sync::Arc;
        use tuliprox_core::{
            model::{AppConfig, MediaToolCapabilities},
            utils::FileLockManager,
        };

        Arc::new(AppConfig {
            config: Arc::new(ArcSwap::default()),
            sources: Arc::new(ArcSwap::default()),
            hdhomerun: Arc::new(ArcSwapOption::default()),
            plugins: Arc::default(),
            api_proxy: Arc::new(ArcSwapOption::default()),
            file_locks: Arc::new(FileLockManager::default()),
            paths: Arc::new(ArcSwap::from_pointee(ConfigPaths {
                home_path: String::new(),
                config_path: dir.to_string_lossy().into_owned(),
                storage_path: String::new(),
                config_file_path: String::new(),
                sources_file_path: String::new(),
                mapping_file_path: None,
                mapping_files_used: None,
                template_file_path: None,
                template_files_used: None,
                failover_file_path: None,
                api_proxy_file_path: String::new(),
                custom_stream_response_path: None,
            })),
            custom_stream_response: Arc::new(ArcSwapOption::default()),
            access_token_secret: [1; 32],
            encrypt_secret: [1; 16],
            media_tools: Arc::new(MediaToolCapabilities::new()),
            failover: Arc::default(),
        })
    }

    struct Warnings(std::sync::Mutex<Vec<String>>);

    impl log::Log for Warnings {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool { metadata.level() <= log::Level::Warn }
        fn log(&self, record: &log::Record<'_>) {
            if record.level() == log::Level::Warn {
                self.0.lock().expect("warnings").push(record.args().to_string());
            }
        }
        fn flush(&self) {}
    }

    static WARNINGS: Warnings = Warnings(std::sync::Mutex::new(Vec::new()));
    static INIT_WARNINGS_LOGGER: std::sync::Once = std::sync::Once::new();

    fn init_warnings_logger() {
        INIT_WARNINGS_LOGGER.call_once(|| {
            log::set_logger(&WARNINGS).expect("logger");
            log::set_max_level(log::LevelFilter::Warn);
        });
    }

    #[tokio::test]
    async fn a_template_path_that_is_not_loaded_is_warned_about() {
        init_warnings_logger();
        let dir = temp_config_dir("msg-warn");
        let outside_file = dir.0.join("outside_secret.txt");
        std::fs::write(&outside_file, "SECRET_LEAK").expect("write outside");
        let app_config = app_config_in(&dir.0);
        let client = reqwest::Client::new();
        let event = NotificationEvent::from_content(&MessageContent::Info("hello".to_string()));
        let templates_dir = dir.0.join("messaging_templates");

        let url = url::Url::from_file_path(&outside_file).expect("outside file url").to_string();
        let bare = outside_file.to_string_lossy().into_owned();
        let relative = "../outside_secret.txt".to_string();
        assert_eq!(TemplateSource::classify(&relative, &templates_dir), TemplateSource::RefusedFile);
        for template in [url, bare, relative] {
            assert_eq!(super::render(&app_config, &client, &template, &event).await, Some(template.clone()));
            let warnings: Vec<String> = WARNINGS
                .0
                .lock()
                .expect("warnings")
                .iter()
                .filter(|warning| warning.contains(&format!("'{template}'")))
                .cloned()
                .collect();
            assert_eq!(
                warnings,
                [format!(
                    "Messaging template '{template}' is sent as text: only file:// URLs of files in {} are loaded",
                    templates_dir.display()
                )]
            );
        }
    }

    #[tokio::test]
    async fn outside_file_template_is_sent_literally_and_templates_dir_file_is_loaded() {
        let dir = temp_config_dir("msg-test");
        let templates_dir = dir.0.join("messaging_templates");
        let outside_file = dir.0.join("outside_secret.txt");
        std::fs::write(&outside_file, "SECRET_LEAK").expect("write outside");
        let inside_file = templates_dir.join("discord_info.templ");
        std::fs::write(&inside_file, "Alert: {{message}}").expect("write inside");

        let app_config = app_config_in(&dir.0);
        let client = reqwest::Client::new();
        let event = NotificationEvent::from_content(&MessageContent::Info("hello".to_string()));

        assert_eq!(super::render(&app_config, &client, "/etc/passwd", &event).await, Some("/etc/passwd".to_string()));

        let outside_url = url::Url::from_file_path(&outside_file).expect("outside file url").to_string();
        assert_eq!(super::render(&app_config, &client, &outside_url, &event).await, Some(outside_url));

        let inside_url = url::Url::from_file_path(&inside_file).expect("inside file url").to_string();
        assert_eq!(super::render(&app_config, &client, &inside_url, &event).await, Some("Alert: hello".to_string()));
    }
}
