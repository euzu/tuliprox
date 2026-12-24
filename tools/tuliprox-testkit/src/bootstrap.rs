use crate::{
    config::{
        is_confined_relative_path, BootstrapConfig, Channel, ExtraConfigFile, FixtureFailoverGroupsRuntime,
        FixtureInputType, FixtureMockHttp, FixturePlugins, FixtureStalker, PolicyContract, RadioConfig, TvConfig,
    },
    TestkitError,
};
use axum::{
    body::Body,
    extract::State,
    http::{header, StatusCode, Uri},
    response::{IntoResponse, Response},
    Router,
};
use std::{
    collections::HashMap,
    fmt::Write,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use tokio::process::{Child, Command};

const FIXTURE_PASSWORD: &str = "testkit-password";

/// The provider protocol the generated fixture input uses, plus the portal settings the
/// emulated Stalker portal needs.
pub struct FixtureInputPlan<'a> {
    pub input_type: FixtureInputType,
    pub stalker: &'a FixtureStalker,
    /// Names of the separate m3u inputs of a failover-group fixture; empty for the single
    /// generated input.
    pub failover_inputs: &'a [String],
    pub failover_runtime: Option<FixtureFailoverGroupsRuntime>,
    /// Managed-channel plugin references rendered on the generated input.
    pub managed_channels: &'a [String],
    /// Managed-channel plugin references rendered on the generated target.
    pub target_managed_channels: &'a [String],
    /// Guide URLs rendered as `epg.sources[].url` on the generated input, with
    /// `{mock_http_url}` already resolved.
    pub epg_sources: &'a [String],
    /// Radio fixture inputs rendered instead of the provider input.
    pub radio: Option<&'a RadioConfig>,
    /// TV fixture inputs rendered instead of the provider input.
    pub tv: Option<&'a TvConfig>,
}

impl FixtureInputPlan<'_> {
    const fn is_stalker(&self) -> bool { matches!(self.input_type, FixtureInputType::Stalker) }
}

/// Files owned by one isolated run. They are written below a unique temporary
/// directory and must never refer to an operator's configuration or storage.
pub struct FixturePaths {
    _directory: TempDir,
    pub root: PathBuf,
    pub config_file: PathBuf,
    pub source_file: PathBuf,
    pub api_proxy_file: PathBuf,
    pub web_root: PathBuf,
}

impl FixturePaths {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        run_id: &str,
        origin_address: SocketAddr,
        tuliprox_address: SocketAddr,
        policy: Option<&PolicyContract>,
        channels: &HashMap<String, Channel>,
        fixture_stream: &crate::config::FixtureStreamOptions,
        add_xtream_output: bool,
        input: &FixtureInputPlan<'_>,
        plugins: Option<&FixturePlugins>,
        mock_http_url: Option<&str>,
        update_on_boot: bool,
    ) -> Result<Self, TestkitError> {
        let directory = tempfile::Builder::new().prefix("tuliprox-testkit-").tempdir()?;
        let root = directory.path().to_path_buf();
        let web_root = root.join("web");
        let storage_dir = root.join("storage");
        let backup_dir = root.join("backup");
        let history_dir = root.join("history");
        std::fs::create_dir_all(web_root.join("static/.well-known"))?;
        std::fs::create_dir_all(&storage_dir)?;
        std::fs::create_dir_all(&backup_dir)?;
        std::fs::create_dir_all(&history_dir)?;

        let radio_media_dir = match input.radio {
            Some(radio) => {
                let dir = root.join("media");
                generate_radio_media(&dir, radio)?;
                Some(dir)
            }
            None => None,
        };
        let tv_media_dir = match input.tv {
            Some(_) => {
                let dir = root.join("media");
                generate_tv_media(&dir)?;
                Some(dir)
            }
            None => None,
        };
        let config_file = root.join("config.yml");
        let source_file = root.join("source.yml");
        let api_proxy_file = root.join("api-proxy.yml");
        let mut config = render_config(
            tuliprox_address,
            &web_root,
            &storage_dir,
            &backup_dir,
            &history_dir,
            &root,
            policy,
            plugins,
            mock_http_url,
            update_on_boot,
            radio_media_dir.as_deref(),
            tv_media_dir.as_deref(),
        )?;
        if let Some(mode) = fixture_stream.hls_startup_mode {
            let _ = writeln!(config,
                "  hls_cache:\n    cache_path: {}\n    max_concurrent_segment_fetches_per_session: 3\n    startup:\n      mode: {mode}",
                yaml_scalar(&root.join("hls-cache")));
            if let Some(strip) = fixture_stream.hls_startup_strip_segments {
                let _ = writeln!(config, "    strip:\n      mode: segments\n      value: {strip}");
            }
        }
        if let Some(block) = render_failover_groups(input.failover_runtime) {
            config.push_str(&block);
        }
        std::fs::write(&config_file, config)?;
        if policy.is_some_and(|p| p.player_api == Some(true)) {
            let admin_line = "admin:$argon2id$v=19$m=19456,t=2,p=1$TjNpMk1qWGMwcm5XMVNUV1BzUlZzSnFtYWFuSzJObVRINnBDVGFEdnpYejZSb3VXYmthdWYzd0ZHcG5kRWpNSQ$dt199nB/Vs2AG21XUHrNEJqCW4v11kaDt4mufXy0fWM:admin\n";
            std::fs::write(root.join("web-users.txt"), admin_line)?;
        }
        let epg_sources = resolve_epg_sources(input.epg_sources, mock_http_url);
        let input = FixtureInputPlan { epg_sources: &epg_sources, ..*input };
        std::fs::write(
            &source_file,
            render_sources(run_id, origin_address, channels, policy, fixture_stream, add_xtream_output, &input),
        )?;
        std::fs::write(&api_proxy_file, render_api_proxy(tuliprox_address, policy))?;

        Ok(Self { _directory: directory, root, config_file, source_file, api_proxy_file, web_root })
    }
}

fn render_failover_groups(runtime: Option<FixtureFailoverGroupsRuntime>) -> Option<String> {
    let runtime = runtime?;
    if runtime.stable_after_secs.is_none() && runtime.same_source_retries.is_none() {
        return None;
    }
    let mut block = String::from("failover_groups:\n  failover:\n");
    if let Some(stable) = runtime.stable_after_secs {
        let _ = writeln!(block, "    stable_after_secs: {stable}");
    }
    if let Some(retries) = runtime.same_source_retries {
        let _ = writeln!(block, "    same_source_retries: {retries}");
    }
    Some(block)
}

impl FixturePaths {
    /// Copies the scenario's extra config files into the isolated config directory, creating
    /// intermediate directories. Sources resolve against `source_root`, destinations against
    /// the run root, which also holds `config.yml`.
    pub fn copy_extra_config_files(&self, files: &[ExtraConfigFile], source_root: &Path) -> Result<(), TestkitError> {
        for file in files {
            if !is_confined_relative_path(&file.destination) {
                return Err(TestkitError::Configuration(format!(
                    "extra config file destination '{}' must stay inside the config directory",
                    file.destination
                )));
            }
            if !is_confined_relative_path(&file.source) {
                return Err(TestkitError::Configuration(format!(
                    "extra config file source '{}' must stay inside the scenario directory",
                    file.source
                )));
            }
            let destination = self.root.join(&file.destination);
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let source = source_root.join(&file.source);
            std::fs::copy(&source, &destination).map_err(|error| {
                TestkitError::Configuration(format!("cannot copy extra config file {}: {error}", source.display()))
            })?;
        }
        Ok(())
    }
}

#[must_use]
pub const fn fixture_password() -> &'static str { FIXTURE_PASSWORD }

#[must_use]
pub fn ffmpeg_available() -> bool {
    std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[allow(clippy::too_many_arguments)]
/// Generates two short WAV files with the fixture artist and
/// title tags. The controller skips radio scenarios without
/// ffmpeg before this runs; a failure here is a hard error.
fn generate_radio_media(dir: &Path, radio: &RadioConfig) -> Result<(), TestkitError> {
    std::fs::create_dir_all(dir)?;
    for index in 0..2 {
        // Fixed filenames keep untrusted artist/title strings out of filesystem paths;
        // tags travel through ffmpeg -metadata arguments.
        let target = dir.join(format!("track-{}.wav", index + 1));
        let source = format!("sine=frequency={}:duration=6", 440 + index * 110);
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                &source,
                "-metadata",
                &format!("title={}", radio.title),
                "-metadata",
                &format!("artist={}", radio.artist),
                "-codec:a",
                "pcm_s16le",
            ])
            .arg(&target)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_err(|error| TestkitError::Protocol(format!("ffmpeg failed to start: {error}")))?;
        if !status.success() {
            return Err(TestkitError::Protocol(format!(
                "ffmpeg failed to generate radio fixture {}",
                target.display()
            )));
        }
    }
    Ok(())
}

/// Generates two short MP4 files with the fixture video titles.
/// The controller skips TV scenarios without ffmpeg before this
/// runs; a failure here is a hard error.
fn generate_tv_media(dir: &Path) -> Result<(), TestkitError> {
    std::fs::create_dir_all(dir)?;
    for (index, title) in ["Test Movie One", "Test Movie Two"].iter().enumerate() {
        let target = dir.join(format!("{title}.mp4"));
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=0x336699:size=640x360:rate=25",
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency={}:sample_rate=48000", 440 + index * 110),
                "-t",
                "6",
                "-metadata",
                &format!("title={title}"),
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(&target)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_err(|error| TestkitError::Protocol(format!("ffmpeg failed to start: {error}")))?;
        if !status.success() {
            return Err(TestkitError::Protocol(format!("ffmpeg failed to generate TV fixture {}", target.display())));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn render_config(
    tuliprox_address: SocketAddr,
    web_root: &Path,
    storage_dir: &Path,
    backup_dir: &Path,
    history_dir: &Path,
    root: &Path,
    policy: Option<&PolicyContract>,
    plugins: Option<&FixturePlugins>,
    mock_http_url: Option<&str>,
    update_on_boot: bool,
    radio_media_dir: Option<&Path>,
    tv_media_dir: Option<&Path>,
) -> Result<String, TestkitError> {
    let user_access_control = policy.is_some_and(|contract| contract.user_access_control);
    let grace = policy.and_then(|contract| contract.grace.as_ref());
    let grace_millis = grace.map_or(0, |contract| contract.timeout_millis);
    let grace_hold = grace.is_none_or(|contract| matches!(contract.mode, crate::oracle::GraceMode::HoldStream));
    let player_api = policy.is_some_and(|p| p.player_api == Some(true));
    let user_ui_enabled = policy.and_then(|p| p.user_ui_enabled).unwrap_or(player_api);
    let web_auth_block = if player_api {
        format!(
            "  auth:\n    enabled: true\n    issuer: tuliprox\n    secret: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n    userfile: {}\n",
            yaml_scalar(&root.join("web-users.txt"))
        )
    } else {
        String::new()
    };
    let mut web_ui_block = format!("web_ui:\n  enabled: true\n  user_ui_enabled: {user_ui_enabled}\n");
    if let Some(player_api_enabled) = policy.and_then(|p| p.player_api_enabled) {
        let _ = writeln!(web_ui_block, "  player_api_enabled: {player_api_enabled}");
    }
    let mut config = format!(
        "api:\n  host: 127.0.0.1\n  port: {}\n  web_root: {}\nworking_dir: {}\nbackup_dir: {}\nuser_access_control: {user_access_control}\nupdate_on_boot: {update_on_boot}\nlog:\n  log_level: debug\n{web_ui_block}{web_auth_block}reverse_proxy:\n  stream:\n    grace_period_millis: {grace_millis}\n    grace_period_hold_stream: {grace_hold}\n    shared_subscriber_idle_timeout_secs: 1\n",
        tuliprox_address.port(),
        yaml_scalar(web_root),
        yaml_scalar(storage_dir),
        yaml_scalar(backup_dir),
    );
    if let Some(policy) = policy {
        if let Some(strategies) = &policy.admission_strategies {
            if strategies.is_empty() {
                config.push_str("    admission_strategies: []\n");
            } else {
                config.push_str("    admission_strategies:\n");
                for strategy in strategies {
                    let encoded = serde_json::to_string(strategy).map_err(|error| {
                        TestkitError::Configuration(format!("cannot render admission strategy: {error}"))
                    })?;
                    let _ = writeln!(config, "      - {}", encoded.trim_matches('\"'));
                }
            }
        }
        if let Some(ttl_ms) = policy.recent_eviction_reentry_ttl_ms {
            let _ = writeln!(config, "    recent_eviction_reentry_ttl_ms: {ttl_ms}");
        }
        if let Some(ttl_secs) = policy.hls_session_ttl_secs {
            let _ = writeln!(config, "    hls_session_ttl_secs: {ttl_secs}");
        }
        if let Some(ttl_secs) = policy.provider_affinity_ttl_secs {
            let _ = writeln!(config, "    provider_affinity_ttl_secs: {ttl_secs}");
        }
        if let Some(wrap) = policy.hls_wrap_media_playlist {
            let _ = writeln!(config, "    hls_wrap_media_playlist: {wrap}");
        }
    }
    let _ = writeln!(
        config,
        "  stream_history:\n    stream_history_enabled: true\n    stream_history_directory: {}\n  rewrite_secret: 0123456789abcdef0123456789abcdef",
        yaml_scalar(history_dir)
    );
    if let Some(media_dir) = radio_media_dir {
        let _ = writeln!(
            config,
            "library:\n  enabled: true\n  scan_directories:\n    - path: {}\n      name: radio-media\n      content_type: music\n",
            yaml_scalar(media_dir)
        );
    }
    if let Some(media_dir) = tv_media_dir {
        let _ = writeln!(
            config,
            "library:\n  enabled: true\n  scan_directories:\n    - path: {}\n      name: tv-media\n      content_type: auto\n",
            yaml_scalar(media_dir)
        );
    }
    if let Some(plugins) = plugins {
        config.push_str(&render_plugins(plugins, mock_http_url)?);
    }
    Ok(config)
}

/// The `plugins:` block of an isolated fixture. A config entry enabled here is also a
/// trust-on-first-use approval in the host; the controller never bypasses the review.
fn render_plugins(plugins: &FixturePlugins, mock_http_url: Option<&str>) -> Result<String, TestkitError> {
    let directory = if Path::new(&plugins.directory).is_absolute() {
        PathBuf::from(&plugins.directory)
    } else {
        std::env::current_dir()?.join(&plugins.directory)
    };
    let directory = directory.canonicalize().map_err(|error| {
        TestkitError::Configuration(format!(
            "plugin directory {} is not readable ({error}); build the bundled plugins first (`make plugins`)",
            directory.display()
        ))
    })?;
    for entry in &plugins.entries {
        let wasm = directory.join(&entry.id).join("plugin.wasm");
        if !wasm.is_file() {
            return Err(TestkitError::Configuration(format!(
                "plugin `{}` is not staged at {}; build the bundled plugins first (`make plugins`)",
                entry.id,
                wasm.display()
            )));
        }
    }
    let batch_size = plugins.batch_size.map(|size| format!("  batch_size: {size}\n")).unwrap_or_default();
    let mut block = format!(
        "plugins:\n  enabled: true\n  directory: {}\n  directories:\n    - {}\n{batch_size}  plugins:\n",
        yaml_scalar(&directory),
        yaml_scalar(&directory)
    );
    for entry in &plugins.entries {
        let settings = render_plugin_settings(&entry.settings, mock_http_url);
        let _ = writeln!(
            block,
            "    - id: {}\n      enabled: {}\n      settings: {}",
            yaml_string(&entry.id),
            entry.enabled,
            settings
        );
    }
    Ok(block)
}

/// Plugin settings as a compact JSON object (a YAML flow mapping). The only template
/// substitution is the scenario's mock HTTP base URL, so a plugin can be pointed at a
/// deterministic local server.
fn render_plugin_settings(settings: &serde_json::Value, mock_http_url: Option<&str>) -> String {
    let rendered = match (settings, mock_http_url) {
        (serde_json::Value::Object(map), Some(url)) => {
            let replaced = map
                .iter()
                .map(|(key, value)| (key.clone(), replace_mock_url(value, url)))
                .collect::<serde_json::Map<_, _>>();
            serde_json::Value::Object(replaced)
        }
        _ => settings.clone(),
    };
    serde_json::to_string(&rendered).unwrap_or_else(|_| "{}".to_owned())
}

fn replace_mock_url(value: &serde_json::Value, url: &str) -> serde_json::Value {
    match value {
        serde_json::Value::String(text) => serde_json::Value::String(text.replace("{mock_http_url}", url)),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(|item| replace_mock_url(item, url)).collect())
        }
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter().map(|(key, item)| (key.clone(), replace_mock_url(item, url))).collect(),
        ),
        other => other.clone(),
    }
}

fn render_sources(
    run_id: &str,
    origin_address: SocketAddr,
    channels: &HashMap<String, Channel>,
    policy: Option<&PolicyContract>,
    fixture_stream: &crate::config::FixtureStreamOptions,
    add_xtream_output: bool,
    input: &FixtureInputPlan<'_>,
) -> String {
    if let Some(tv) = input.tv {
        return format!(
            "inputs:\n  - name: test-library\n    type: library\n  - name: test-tv\n    type: tv_channel\n    channels:\n      - name: {}\n        schedule:\n          - mode: flood\nsources:\n  - inputs:\n      - test-library\n      - test-tv\n    targets:\n      - name: testkit\n        output:\n          - type: m3u\n",
            yaml_string(&tv.channel_name)
        );
    }
    if let Some(radio) = input.radio {
        return format!(
            "inputs:\n  - name: test-music\n    type: music_library\n  - name: test-radio\n    type: music_radio\n    radio:\n      stations:\n        - name: {}\n          order: sequential\n          format: mp3\n          bitrate_kbps: 96\n          idle: on_demand\nsources:\n  - inputs:\n      - test-music\n      - test-radio\n    targets:\n      - name: testkit\n        output:\n          - type: m3u\n",
            yaml_string(&radio.station_name)
        );
    }
    let mut markers = channels.values().map(|channel| channel.origin_marker).collect::<Vec<_>>();
    markers.sort_unstable();
    markers.dedup();
    if markers.is_empty() {
        markers.push(17);
    }
    let marker_comment = markers.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
    let provider_config = render_provider_input(run_id, origin_address, policy, input);
    let share_hls = fixture_stream.share_live_hls;
    let share_mpeg_ts = fixture_stream.share_live_mpeg_ts;
    let extra_output = if add_xtream_output { "          - type: xtream\n" } else { "" };
    let source_inputs = render_source_input_names(input);
    let failover_options =
        if input.failover_inputs.is_empty() { "" } else { "          failover_groups:\n            enabled: true\n" };
    let target_managed_channels = render_target_managed_channels("        ", input.target_managed_channels);
    format!(
        "inputs:\n{provider_config}sources:\n  - inputs:\n{source_inputs}    targets:\n      - name: testkit\n        output:\n          - type: m3u\n{extra_output}{target_managed_channels}        options:\n          share_live_streams:\n            hls: {share_hls}\n            mpeg_ts: {share_mpeg_ts}\n{failover_options}# Origin markers for this fixture: {marker_comment}\n"
    )
}

fn render_source_input_names(input: &FixtureInputPlan<'_>) -> String {
    if input.failover_inputs.is_empty() {
        return "      - testkit-origin\n".to_owned();
    }
    input.failover_inputs.iter().fold(String::new(), |mut rendered, name| {
        let _ = writeln!(rendered, "      - {}", yaml_string(name));
        rendered
    })
}

fn render_provider_input(
    run_id: &str,
    origin_address: SocketAddr,
    policy: Option<&PolicyContract>,
    input: &FixtureInputPlan<'_>,
) -> String {
    if input.is_stalker() {
        return render_stalker_input(origin_address, input);
    }
    if !input.failover_inputs.is_empty() {
        return render_failover_inputs(run_id, origin_address, input);
    }
    render_provider_pool(run_id, origin_address, policy, input.managed_channels, input.epg_sources)
}

/// The `managed_channels` list of one input, indented for that input's block.
fn render_managed_channels(indent: &str, channels: &[String]) -> String {
    if channels.is_empty() {
        return String::new();
    }
    let mut rendered = format!("{indent}managed_channels:\n");
    for channel in channels {
        let _ = writeln!(rendered, "{indent}  - {}", yaml_string(channel));
    }
    rendered
}

/// The `managed_channels` list of the target. A target binding is a mapping with a
/// `plugin` key; the stage keeps its default.
fn render_target_managed_channels(indent: &str, channels: &[String]) -> String {
    if channels.is_empty() {
        return String::new();
    }
    let mut rendered = format!("{indent}managed_channels:\n");
    for channel in channels {
        let _ = writeln!(rendered, "{indent}  - plugin: {}", yaml_string(channel));
    }
    rendered
}

/// The `epg.sources` list of one input, indented for that input's block.
fn render_epg_sources(indent: &str, urls: &[String]) -> String {
    if urls.is_empty() {
        return String::new();
    }
    let mut rendered = format!("{indent}epg:\n{indent}  sources:\n");
    for url in urls {
        let _ = writeln!(rendered, "{indent}    - url: {}", yaml_string(url));
    }
    rendered
}

/// Guide URLs with `{mock_http_url}` replaced by the mock server address. Without a mock
/// server the placeholder stays, like in plugin settings.
fn resolve_epg_sources(sources: &[String], mock_http_url: Option<&str>) -> Vec<String> {
    sources
        .iter()
        .map(|source| match mock_http_url {
            Some(url) => source.replace("{mock_http_url}", url),
            None => source.clone(),
        })
        .collect()
}

/// The fixture input for the emulated Stalker portal.
///
/// The portal URL keeps the `/stalker_portal/c/` web-UI path a real Ministra install uses;
/// the SUT derives its load endpoints from it. `endpoint_preference: server_load` pins the
/// endpoint the fixture answers on, so a scenario never depends on the fallback order.
fn render_stalker_input(origin_address: SocketAddr, input: &FixtureInputPlan<'_>) -> String {
    let stalker = input.stalker;
    format!(
        "  - name: testkit-origin\n    type: stalker\n    url: 'http://{origin_address}/stalker_portal/c/'\n{}{}    stalker:\n      auth_mode: mac_only\n      mag_preset: {}\n      endpoint_preference: server_load\n      device:\n        mac_address: {}\n",
        render_managed_channels("    ", input.managed_channels),
        render_epg_sources("    ", input.epg_sources),
        yaml_string(&stalker.mag_preset),
        yaml_string(&stalker.mac_address)
    )
}

/// One m3u input per failover member. Each input is served as its own origin account with
/// the member-shaped catalog (live channels only, stable stream ids).
fn render_failover_inputs(run_id: &str, origin_address: SocketAddr, input: &FixtureInputPlan<'_>) -> String {
    input.failover_inputs.iter().enumerate().fold(String::new(), |mut rendered, (idx, name)| {
        let group_title_param = if idx == 0 { "&group_title=General" } else { "" };
        let _ = writeln!(
            rendered,
            "  - name: {}\n    type: m3u\n    url: http://{origin_address}/catalog/input.m3u?run={run_id}&account={name}&failover_member=true{group_title_param}\n{}{}",
            yaml_string(name),
            render_managed_channels("    ", input.managed_channels),
            render_epg_sources("    ", input.epg_sources)
        );
        rendered
    })
}

fn render_provider_pool(
    run_id: &str,
    origin_address: SocketAddr,
    policy: Option<&PolicyContract>,
    managed_channels: &[String],
    epg_sources: &[String],
) -> String {
    let accounts = policy.map(|contract| contract.provider_pool.as_slice()).unwrap_or_default();
    if let Some((root, aliases)) = accounts.split_first() {
        let mut rendered = format!(
            "  - name: testkit-origin\n    type: m3u\n    url: http://{origin_address}/catalog/input.m3u?run={run_id}&account={}\n    max_connections: {}\n{}{}",
            root.name,
            root.max_connections,
            render_managed_channels("    ", managed_channels),
            render_epg_sources("    ", epg_sources)
        );
        if let Some(priority) = root.priority {
            let _ = writeln!(rendered, "    priority: {priority}");
        }
        if !aliases.is_empty() {
            rendered.push_str("    aliases:\n");
            for alias in aliases {
                let _ = writeln!(
                    rendered,
                    "      - name: {}\n        url: http://{origin_address}/catalog/input.m3u?run={run_id}&account={}\n        max_connections: {}",
                    yaml_string(&alias.name),
                    alias.name,
                    alias.max_connections
                );
                if let Some(priority) = alias.priority {
                    let _ = writeln!(rendered, "        priority: {priority}");
                }
            }
        }
        rendered
    } else {
        let provider_limit = policy
            .and_then(|contract| contract.provider_max_connections)
            .map_or_else(String::new, |limit| format!("    max_connections: {limit}\n"));
        format!(
            "  - name: testkit-origin\n    type: m3u\n    url: http://{origin_address}/catalog/input.m3u?run={run_id}\n{provider_limit}{}{}",
            render_managed_channels("    ", managed_channels),
            render_epg_sources("    ", epg_sources)
        )
    }
}

fn render_api_proxy(tuliprox_address: SocketAddr, policy: Option<&PolicyContract>) -> String {
    let mut output = format!(
        "server:\n  - name: testkit\n    protocol: http\n    host: 127.0.0.1\n    port: \"{}\"\n    timezone: UTC\n    message: Tuliprox testkit\nuser:\n  - target: testkit\n    credentials:\n",
        tuliprox_address.port()
    );
    if let Some(policy) = policy {
        for (username, user) in &policy.users {
            let mut extra = String::new();
            if let Some(filter) = &user.filter {
                let _ = writeln!(extra, "        filter: {}", yaml_string(filter));
            }
            if let Some(ui_enabled) = user.ui_enabled {
                let _ = writeln!(extra, "        ui_enabled: {ui_enabled}");
            } else if policy.player_api == Some(true) {
                let _ = writeln!(extra, "        ui_enabled: true");
            }
            if let Some(features) = &user.player_features {
                let mut features_block = String::new();
                if let Some(v) = features.api_enabled {
                    let _ = writeln!(features_block, "          api_enabled: {v}");
                }
                if let Some(v) = features.source_switch {
                    let _ = writeln!(features_block, "          source_switch: {v}");
                }
                if let Some(v) = features.joinable_streams {
                    let _ = writeln!(features_block, "          joinable_streams: {v}");
                }
                if let Some(v) = features.free_shared_joins {
                    let _ = writeln!(features_block, "          free_shared_joins: {v}");
                }
                if let Some(v) = features.max_free_shared_joins {
                    let _ = writeln!(features_block, "          max_free_shared_joins: {v}");
                }
                if !features_block.is_empty() {
                    extra.push_str("        player_features:\n");
                    extra.push_str(&features_block);
                }
            }
            let _ = write!(
                output,
                "      - username: {}\n        password: {}\n        proxy: reverse\n        server: testkit\n        max_connections: {}\n        soft_connections: {}\n        status: Active\n{extra}",
                yaml_string(username),
                FIXTURE_PASSWORD,
                user.max_connections,
                user.soft_connections,
            );
        }
    }
    if !output.contains("      - username:") {
        output.push_str("      - username: testkit\n        password: testkit-password\n        proxy: reverse\n        server: testkit\n        status: Active\n");
    }
    output
}

fn yaml_scalar(path: &Path) -> String { yaml_string(&path.to_string_lossy()) }

fn yaml_string(value: &str) -> String { format!("'{}'", value.replace('\'', "''")) }

/// Owns only the SUT process launched for this run and waits for its explicit readiness endpoint.
pub struct IsolatedSut {
    child: Child,
}

/// Owns every process and every generated file used by one self-contained
/// Tuliprox scenario. The fixture never adopts an externally running process.
pub struct IsolatedFixture {
    pub paths: FixturePaths,
    pub base_url: String,
    pub origin_control_url: String,
    origin: Child,
    sut: IsolatedSut,
    /// Controller-owned static HTTP endpoints (a mock ESPN API); aborted on drop.
    _mock_http: Option<MockHttpFixture>,
}

/// Static loopback HTTP responses for a plugin or other fixture client. Served from the
/// controller process, so no extra binary or port allocation is visible to the scenario.
struct MockHttpFixture {
    task: tokio::task::JoinHandle<()>,
    base_url: String,
}

impl MockHttpFixture {
    async fn start(config: &FixtureMockHttp, scenario_directory: &Path) -> Result<Self, TestkitError> {
        let mut routes: HashMap<String, Vec<u8>> = HashMap::new();
        for route in &config.routes {
            let fixture = scenario_directory.join(&route.fixture);
            let body = std::fs::read_to_string(&fixture).map_err(|error| {
                TestkitError::Configuration(format!("cannot read mock HTTP fixture {}: {error}", fixture.display()))
            })?;
            let body = render_mock_template(&body, config.now_unix)?;
            routes.insert(route.path.clone(), body.into_bytes());
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let state = Arc::new(routes);
        let task = tokio::spawn(async move {
            let app = Router::new().fallback(mock_http_response).with_state(state);
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self { task, base_url: format!("http://{address}") })
    }
}

impl Drop for MockHttpFixture {
    fn drop(&mut self) { self.task.abort(); }
}

/// Renders the `{{now_*}}` tokens of a mock body from the scenario clock, so a payload can
/// name an event time relative to the frozen plugin clock instead of a fixed date.
fn render_mock_template(body: &str, now_unix: Option<i64>) -> Result<String, TestkitError> {
    if !body.contains("{{") {
        return Ok(body.to_owned());
    }
    let Some(now) = now_unix else {
        return Err(TestkitError::Configuration(
            "a mock_http body uses a {{now_*}} token but mock_http.now_unix is not set".to_owned(),
        ));
    };
    let mut rendered = String::with_capacity(body.len());
    let mut rest = body;
    while let Some(open) = rest.find("{{") {
        rendered.push_str(&rest[..open]);
        let after = &rest[open + 2..];
        let Some(close) = after.find("}}") else {
            return Err(TestkitError::Configuration("unterminated {{ token in a mock_http body".to_owned()));
        };
        let token = after[..close].trim();
        let value = mock_token_value(token, now)?;
        rendered.push_str(&value);
        rest = &after[close + 2..];
    }
    rendered.push_str(rest);
    Ok(rendered)
}

fn mock_token_value(token: &str, now: i64) -> Result<String, TestkitError> {
    let (name, argument) =
        token.split_once(':').map_or((token, None), |(name, value)| (name.trim(), Some(value.trim())));
    let offset: i64 = match argument {
        Some(value) => value.parse::<i64>().map_err(|_| {
            TestkitError::Configuration(format!("mock_http token '{{{{{token}}}}}' needs an integer argument"))
        })?,
        None => 0,
    };
    match name {
        "now_plus_seconds" => Ok(rfc3339_utc(now.saturating_add(offset))),
        "now_plus_hours" => Ok(rfc3339_utc(now.saturating_add(offset.saturating_mul(3600)))),
        "now_date" => Ok(date_utc(now)),
        "now_date_plus_days" => Ok(date_utc(now.saturating_add(offset.saturating_mul(86_400)))),
        "now_xmltv_plus_hours" => Ok(xmltv_utc(now.saturating_add(offset.saturating_mul(3600)))),
        other => Err(TestkitError::Configuration(format!("unknown mock_http token '{{{{{other}}}}}'"))),
    }
}

/// `2026-11-29T20:00:00Z`.
fn rfc3339_utc(unix: i64) -> String {
    chrono::DateTime::from_timestamp(unix, 0)
        .map(|instant| instant.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default()
}

/// `20261129`, the ESPN scoreboard `dates` key.
fn date_utc(unix: i64) -> String {
    chrono::DateTime::from_timestamp(unix, 0).map(|instant| instant.format("%Y%m%d").to_string()).unwrap_or_default()
}

/// `20261129200000 +0000`, the XMLTV programme time form.
fn xmltv_utc(unix: i64) -> String {
    chrono::DateTime::from_timestamp(unix, 0)
        .map(|instant| instant.format("%Y%m%d%H%M%S +0000").to_string())
        .unwrap_or_default()
}

async fn mock_http_response(State(routes): State<Arc<HashMap<String, Vec<u8>>>>, uri: Uri) -> Response {
    match routes.get(uri.path()) {
        Some(body) => ([(header::CONTENT_TYPE, "application/json")], Body::from(body.clone())).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

impl IsolatedFixture {
    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        bootstrap: &BootstrapConfig,
        working_directory: &Path,
        testkit_binary: &Path,
        run_id: &str,
        origin_config: Option<&crate::config::OriginConfig>,
        policy: Option<&PolicyContract>,
        channels: &HashMap<String, Channel>,
        fixture_stream: &crate::config::FixtureStreamOptions,
        add_xtream_output: bool,
        input: &FixtureInputPlan<'_>,
        mock_http: Option<&FixtureMockHttp>,
        plugins: Option<&FixturePlugins>,
        update_on_boot: bool,
    ) -> Result<Self, TestkitError> {
        const MAX_START_ATTEMPTS: usize = 5;
        let mut last_error = None;

        for attempt in 1..=MAX_START_ATTEMPTS {
            // Keep the scenario run id on every attempt: playback validation checks frames against
            // it, and a failed attempt already stopped its origin, so no stale frames can leak in.
            match Self::start_attempt(
                bootstrap,
                working_directory,
                testkit_binary,
                run_id,
                origin_config,
                policy,
                channels,
                fixture_stream,
                add_xtream_output,
                input,
                mock_http,
                plugins,
                update_on_boot,
            )
            .await
            {
                Ok(env) => {
                    if attempt > 1 {
                        eprintln!("Bootstrap succeeded on attempt {attempt}/{MAX_START_ATTEMPTS}");
                    }
                    return Ok(env);
                }
                Err(error) => {
                    eprintln!("Bootstrap start attempt {attempt}/{MAX_START_ATTEMPTS} failed: {error}; retrying with fresh ports...");
                    last_error = Some(error);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }

        Err(last_error.unwrap_or_else(|| TestkitError::Protocol("failed to bootstrap environment".to_owned())))
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_attempt(
        bootstrap: &BootstrapConfig,
        working_directory: &Path,
        testkit_binary: &Path,
        run_id: &str,
        origin_config: Option<&crate::config::OriginConfig>,
        policy: Option<&PolicyContract>,
        channels: &HashMap<String, Channel>,
        fixture_stream: &crate::config::FixtureStreamOptions,
        add_xtream_output: bool,
        input: &FixtureInputPlan<'_>,
        mock_http: Option<&FixtureMockHttp>,
        plugins: Option<&FixturePlugins>,
        update_on_boot: bool,
    ) -> Result<Self, TestkitError> {
        let mock_http_fixture = match mock_http {
            Some(config) => Some(MockHttpFixture::start(config, working_directory).await?),
            None => None,
        };
        let mock_http_url = mock_http_fixture.as_ref().map(|fixture| fixture.base_url.clone());
        let origin_address = reserve_loopback_address()?;
        let origin_control_address = reserve_loopback_address()?;
        let tuliprox_address = reserve_loopback_address()?;
        let paths = FixturePaths::create(
            run_id,
            origin_address,
            tuliprox_address,
            policy,
            channels,
            fixture_stream,
            add_xtream_output,
            input,
            plugins,
            mock_http_url.as_deref(),
            update_on_boot,
        )?;
        paths.copy_extra_config_files(&bootstrap.extra_config_files, working_directory)?;
        run_radio_prescan(input.radio.is_some() || input.tv.is_some(), bootstrap, &paths).await?;
        let markers = fixture_markers(channels);
        let mut origin_cmd = Command::new(testkit_binary);
        let catalog = catalog_entries(channels);
        origin_cmd
            .arg("origin")
            .arg("--listen")
            .arg(origin_address.to_string())
            .arg("--control-listen")
            .arg(origin_control_address.to_string())
            .arg("--run-id")
            .arg(run_id)
            .arg("--markers")
            .arg(markers)
            .arg("--catalog")
            .arg(serde_json::to_string(&catalog).map_err(|error| TestkitError::Configuration(error.to_string()))?);
        let mut hls_markers = channels
            .values()
            .filter(|channel| channel.protocol == "hls")
            .map(|channel| channel.origin_marker)
            .collect::<Vec<_>>();
        hls_markers.sort_unstable();
        hls_markers.dedup();
        if !hls_markers.is_empty() {
            origin_cmd.arg("--hls-markers").arg(hls_markers.iter().map(u32::to_string).collect::<Vec<_>>().join(","));
        }
        if let Some(origin_cfg) = origin_config {
            if let Some(profile) = &origin_cfg.hls_profile {
                origin_cmd.arg("--hls-profile").arg(
                    serde_json::to_string(profile).map_err(|error| TestkitError::Configuration(error.to_string()))?,
                );
            }
            if let Some(limit) = origin_cfg.account_limit {
                origin_cmd.arg("--account-limit").arg(limit.to_string());
            }
            if let Some(latency_ms) = origin_cfg.connect_latency_ms {
                origin_cmd.arg("--connect-latency-ms").arg(latency_ms.to_string());
            }
            if let Some(mode) = origin_cfg.limit_mode {
                let mode_str = match mode {
                    crate::origin_transport::OriginLimitMode::ObserveOnly => "observe_only",
                    crate::origin_transport::OriginLimitMode::RejectNew => "reject_new",
                    crate::origin_transport::OriginLimitMode::EvictOldest => "evict_oldest",
                };
                origin_cmd.arg("--limit-mode").arg(mode_str);
            }
        }
        if input.stalker.refuse_create_link_once {
            origin_cmd.arg("--stalker-refuse-create-link-once");
        }
        if input.stalker.separate_descriptor_command {
            origin_cmd.arg("--stalker-separate-descriptor-command");
        }
        if !input.stalker.refuse_create_link_markers.is_empty() {
            let markers =
                input.stalker.refuse_create_link_markers.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
            origin_cmd.arg("--stalker-refuse-create-link-markers").arg(markers);
        }
        let mut origin = origin_cmd.current_dir(working_directory).spawn()?;
        let origin_health = format!("http://{origin_control_address}/health");
        if let Err(error) = wait_for_http_ready(&mut origin, &origin_health, Duration::from_secs(10)).await {
            let _ = stop_child(&mut origin).await;
            return Err(error);
        }
        let base_url = format!("http://{tuliprox_address}");
        let rendered = render_bootstrap(bootstrap, &paths, &base_url)?;
        let sut = match IsolatedSut::start(&rendered, working_directory).await {
            Ok(sut) => sut,
            Err(error) => {
                let _ = stop_child(&mut origin).await;
                return Err(error);
            }
        };
        let origin_control_url = format!("http://{origin_control_address}");
        Ok(Self { paths, base_url, origin_control_url, origin, sut, _mock_http: mock_http_fixture })
    }

    pub fn sut_pid(&self) -> Option<u32> { self.sut.child.id() }

    pub async fn stop(mut self) -> Result<(), TestkitError> {
        let sut_result = self.sut.stop().await;
        let origin_result = stop_child(&mut self.origin).await;
        match (sut_result, origin_result) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
            (Err(sut_error), Err(origin_error)) => Err(TestkitError::Protocol(format!(
                "Tuliprox cleanup failed ({sut_error}); origin cleanup failed ({origin_error})"
            ))),
        }
    }
}

fn reserve_loopback_address() -> Result<SocketAddr, TestkitError> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    drop(listener);
    Ok(address)
}

/// The origin catalog the provider M3U advertises, one entry per marker. A scenario may
/// give a channel a realistic name, group and tvg-id (for example a sports event stream).
fn catalog_entries(channels: &HashMap<String, Channel>) -> Vec<serde_json::Value> {
    let mut markers = channels.values().map(|channel| channel.origin_marker).collect::<Vec<_>>();
    markers.sort_unstable();
    markers.dedup();
    markers
        .into_iter()
        .map(|marker| {
            let channel = channels.values().find(|channel| channel.origin_marker == marker);
            serde_json::json!({
                "marker": marker,
                "name": channel
                    .and_then(|channel| channel.name.clone())
                    .unwrap_or_else(|| format!("Test channel {marker}")),
                "group": channel.and_then(|channel| channel.group.clone()).unwrap_or_default(),
                "tvg_id": channel
                    .and_then(|channel| channel.tvg_id.clone())
                    .unwrap_or_else(|| format!("test-{marker}")),
            })
        })
        .collect()
}

fn fixture_markers(channels: &HashMap<String, Channel>) -> String {
    let mut markers = channels.values().map(|channel| channel.origin_marker).collect::<Vec<_>>();
    markers.sort_unstable();
    markers.dedup();
    if markers.is_empty() {
        markers.push(17);
    }
    markers.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
}

/// Runs the SUT library scan CLI against the fixture config so
/// the boot playlist update finds a catalog. The boot update
/// reads the catalog but never scans, so radio fixtures scan first.
async fn run_radio_prescan(radio: bool, bootstrap: &BootstrapConfig, paths: &FixturePaths) -> Result<(), TestkitError> {
    if !radio {
        return Ok(());
    }
    let rendered = render_bootstrap(bootstrap, paths, "http://127.0.0.1")?;
    let mut command = Command::new(&rendered.command);
    command.arg("--scan-library");
    for argument in &rendered.arguments {
        if argument != "-s" && argument != "--server" {
            command.arg(argument);
        }
    }
    command
        .envs(&rendered.env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let status = command
        .status()
        .await
        .map_err(|error| TestkitError::Protocol(format!("radio fixture scan failed to start: {error}")))?;
    if !status.success() {
        return Err(TestkitError::Protocol(format!("radio fixture scan failed: {status}")));
    }
    Ok(())
}

fn render_bootstrap(
    bootstrap: &BootstrapConfig,
    paths: &FixturePaths,
    base_url: &str,
) -> Result<BootstrapConfig, TestkitError> {
    let render = |value: &str| {
        value
            .replace("{config_file}", &paths.config_file.to_string_lossy())
            .replace("{source_file}", &paths.source_file.to_string_lossy())
            .replace("{api_proxy_file}", &paths.api_proxy_file.to_string_lossy())
            .replace("{run_directory}", &paths.root.to_string_lossy())
            .replace("{base_url}", base_url)
    };
    let command = resolve_environment_command(&render(&bootstrap.command))?;
    Ok(BootstrapConfig {
        command,
        arguments: bootstrap.arguments.iter().map(|argument| render(argument)).collect(),
        readiness_url: render(&bootstrap.readiness_url),
        readiness_timeout_millis: bootstrap.readiness_timeout_millis,
        extra_config_files: bootstrap.extra_config_files.clone(),
        env: bootstrap.env.clone(),
    })
}

fn resolve_environment_command(command: &str) -> Result<String, TestkitError> {
    let Some(variable) = command.strip_prefix("${env:").and_then(|value| value.strip_suffix('}')) else {
        return Ok(command.to_owned());
    };
    std::env::var(variable).map_err(|_| {
        TestkitError::Configuration(format!("bootstrap command environment variable {variable} is not set"))
    })
}

async fn wait_for_http_ready(child: &mut Child, readiness_url: &str, timeout: Duration) -> Result<(), TestkitError> {
    let deadline = tokio::time::Instant::now() + timeout;
    let client = reqwest::Client::new();
    loop {
        if let Some(status) = child.try_wait()? {
            return Err(TestkitError::Protocol(format!("fixture process exited before readiness: {status}")));
        }
        if client.get(readiness_url).send().await.is_ok_and(|response| response.status().is_success()) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(TestkitError::Protocol(format!("fixture process did not become ready at {readiness_url}")));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn stop_child(child: &mut Child) -> Result<(), TestkitError> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    child.start_kill()?;
    tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .map_err(|_| TestkitError::Protocol("fixture process did not exit during cleanup".to_owned()))??;
    Ok(())
}

impl IsolatedSut {
    pub async fn start(config: &BootstrapConfig, working_directory: &Path) -> Result<Self, TestkitError> {
        if config.command.trim().is_empty() || config.readiness_url.trim().is_empty() {
            return Err(TestkitError::Configuration("bootstrap command and readiness URL are required".to_owned()));
        }
        let mut command = Command::new(&config.command);
        command.args(&config.arguments).current_dir(working_directory);
        command.envs(&config.env);
        Self::start_command(
            command,
            &config.readiness_url,
            Duration::from_millis(config.readiness_timeout_millis.max(1)),
        )
        .await
    }

    /// Starts a run-owned command with caller-selected output handling and the usual readiness/cleanup contract.
    pub async fn start_command(
        mut command: Command,
        readiness_url: &str,
        readiness_timeout: Duration,
    ) -> Result<Self, TestkitError> {
        let child = command.kill_on_drop(true).spawn()?;
        let mut sut = Self { child };
        if let Err(startup_error) = sut.wait_ready(readiness_url, readiness_timeout).await {
            if let Err(cleanup_error) = sut.stop().await {
                return Err(TestkitError::Protocol(format!(
                    "isolated Tuliprox startup failed ({startup_error}) and cleanup failed ({cleanup_error})"
                )));
            }
            return Err(startup_error);
        }
        Ok(sut)
    }

    async fn wait_ready(&mut self, readiness_url: &str, timeout: Duration) -> Result<(), TestkitError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let client = reqwest::Client::new();
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Err(TestkitError::Protocol(format!(
                    "isolated Tuliprox process exited before readiness: {status}"
                )));
            }
            if let Ok(response) = client.get(readiness_url).send().await {
                if response.status().is_success() {
                    return Ok(());
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(TestkitError::Protocol("isolated Tuliprox process did not become ready".to_owned()));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub async fn stop(mut self) -> Result<(), TestkitError> {
        if self.child.try_wait()?.is_none() {
            self.child.start_kill()?;
            self.child.wait().await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn early_process_exit_does_not_wait_for_the_readiness_deadline() {
        let config = BootstrapConfig {
            env: std::collections::BTreeMap::new(),
            command: "false".to_owned(),
            arguments: Vec::new(),
            readiness_url: "http://127.0.0.1:1/ready".to_owned(),
            readiness_timeout_millis: 5_000,
            extra_config_files: Vec::new(),
        };
        let started_at = tokio::time::Instant::now();
        let result = IsolatedSut::start(&config, Path::new("/tmp")).await;
        assert!(matches!(result, Err(TestkitError::Protocol(message)) if message.contains("exited before readiness")));
        assert!(started_at.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn fixture_files_are_run_scoped_and_contain_no_operator_paths() -> Result<(), TestkitError> {
        let policy = PolicyContract {
            user_access_control: true,
            users: HashMap::from([(
                "fixture-user".to_owned(),
                crate::config::UserPolicy {
                    max_connections: 1,
                    soft_connections: 0,
                    filter: None,
                    ui_enabled: None,
                    player_features: None,
                },
            )]),
            admission_strategies: Some(vec![crate::oracle::AdmissionStrategy::EvictUserSameIpLatest]),
            hls_session_ttl_secs: Some(2),
            provider_affinity_ttl_secs: Some(6),
            hls_wrap_media_playlist: Some(false),
            ..Default::default()
        };
        let channels = HashMap::from([(
            "fixture-channel".to_owned(),
            Channel { origin_marker: 17, protocol: "xtream_ts".to_owned(), name: None, group: None, tvg_id: None },
        )]);
        let fixture = FixturePaths::create(
            "fixture-run",
            "127.0.0.1:9910".parse::<SocketAddr>().map_err(|error| TestkitError::Configuration(error.to_string()))?,
            "127.0.0.1:8901".parse::<SocketAddr>().map_err(|error| TestkitError::Configuration(error.to_string()))?,
            Some(&policy),
            &channels,
            &crate::config::FixtureStreamOptions::default(),
            false,
            &FixtureInputPlan {
                input_type: crate::config::FixtureInputType::M3u,
                stalker: &crate::config::FixtureStalker::default(),
                failover_inputs: &[],
                failover_runtime: None,
                managed_channels: &[],
                target_managed_channels: &[],
                epg_sources: &[],
                radio: None,
                tv: None,
            },
            None,
            None,
            true,
        )?;
        let config = std::fs::read_to_string(&fixture.config_file)?;
        let source = std::fs::read_to_string(&fixture.source_file)?;
        let api_proxy = std::fs::read_to_string(&fixture.api_proxy_file)?;

        assert!(config.contains(fixture.root.to_string_lossy().as_ref()));
        assert!(config.contains("    hls_session_ttl_secs: 2\n"), "{config}");
        assert!(config.contains("    provider_affinity_ttl_secs: 6\n"), "{config}");
        assert!(config.contains("    hls_wrap_media_playlist: false\n"), "{config}");
        assert!(source.contains("fixture-run"));
        assert!(api_proxy.contains("fixture-user"));
        let expected_paths = [
            fixture.root.join("web"),
            fixture.root.join("storage"),
            fixture.root.join("backup"),
            fixture.root.join("history"),
        ];
        for expected in &expected_paths {
            assert!(
                expected.starts_with(&fixture.root),
                "fixture path {} must stay under the fixture root {}",
                expected.display(),
                fixture.root.display()
            );
            assert!(
                config.contains(expected.to_string_lossy().as_ref()),
                "rendered config must reference fixture path {}",
                expected.display()
            );
        }
        Ok(())
    }

    fn m3u_input() -> FixtureInputPlan<'static> {
        FixtureInputPlan {
            input_type: crate::config::FixtureInputType::M3u,
            stalker: Box::leak(Box::new(crate::config::FixtureStalker::default())),
            failover_inputs: &[],
            failover_runtime: None,
            managed_channels: &[],
            target_managed_channels: &[],
            epg_sources: &[],
            radio: None,
            tv: None,
        }
    }

    #[test]
    fn stalker_input_renders_a_portal_url_and_device_identity() {
        let stalker = crate::config::FixtureStalker {
            mac_address: "00:1A:79:00:00:09".to_owned(),
            mag_preset: "ministra_modern".to_owned(),
            refuse_create_link_once: true,
            refuse_create_link_markers: vec![19],
            separate_descriptor_command: false,
        };
        let plan = FixtureInputPlan {
            input_type: crate::config::FixtureInputType::Stalker,
            stalker: &stalker,
            failover_inputs: &[],
            failover_runtime: None,
            managed_channels: &[],
            target_managed_channels: &[],
            epg_sources: &[],
            radio: None,
            tv: None,
        };
        let source = render_sources(
            "run",
            "127.0.0.1:9910".parse().unwrap(),
            &HashMap::new(),
            None,
            &crate::config::FixtureStreamOptions::default(),
            false,
            &plan,
        );

        assert!(source.contains("type: stalker"), "{source}");
        assert!(source.contains("http://127.0.0.1:9910/stalker_portal/c/"), "{source}");
        assert!(source.contains("mac_address: '00:1A:79:00:00:09'"), "{source}");
        assert!(source.contains("mag_preset: 'ministra_modern'"), "{source}");
        assert!(!source.contains("catalog/input.m3u"), "{source}");
    }

    #[test]
    fn render_sources_with_mpeg_ts_sharing_disabled() {
        let opts = crate::config::FixtureStreamOptions {
            share_live_hls: true,
            share_live_mpeg_ts: false,
            ..crate::config::FixtureStreamOptions::default()
        };
        let source =
            render_sources("run", "127.0.0.1:9910".parse().unwrap(), &HashMap::new(), None, &opts, false, &m3u_input());
        assert!(source.contains("mpeg_ts: false"));
        assert!(source.contains("hls: true"));
        assert!(!source.contains("type: xtream"));
    }

    #[test]
    fn managed_channel_references_render_on_the_generated_input() {
        let references = vec!["plugin:matchday".to_owned()];
        let plan = FixtureInputPlan {
            input_type: crate::config::FixtureInputType::M3u,
            stalker: &crate::config::FixtureStalker::default(),
            failover_inputs: &[],
            failover_runtime: None,
            managed_channels: &references,
            target_managed_channels: &[],
            epg_sources: &[],
            radio: None,
            tv: None,
        };
        let source = render_sources(
            "run",
            "127.0.0.1:9910".parse().unwrap(),
            &HashMap::new(),
            None,
            &crate::config::FixtureStreamOptions::default(),
            false,
            &plan,
        );
        assert!(source.contains("    managed_channels:\n      - 'plugin:matchday'\n"), "{source}");
    }

    #[test]
    fn target_managed_references_render_on_the_target() {
        let references = vec!["plugin:matchday".to_owned()];
        let plan = FixtureInputPlan {
            input_type: crate::config::FixtureInputType::M3u,
            stalker: &crate::config::FixtureStalker::default(),
            failover_inputs: &[],
            failover_runtime: None,
            managed_channels: &[],
            target_managed_channels: &references,
            epg_sources: &[],
            radio: None,
            tv: None,
        };
        let source = render_sources(
            "run",
            "127.0.0.1:9910".parse().unwrap(),
            &HashMap::new(),
            None,
            &crate::config::FixtureStreamOptions::default(),
            false,
            &plan,
        );
        assert!(source.contains("        managed_channels:\n          - plugin: 'plugin:matchday'\n"), "{source}");
        assert!(!source.contains("\n    managed_channels:"), "no input binding: {source}");
    }

    #[test]
    fn guide_sources_render_on_the_generated_input() {
        let guides = vec!["http://127.0.0.1:9911/guide.xmltv".to_owned()];
        let plan = FixtureInputPlan {
            input_type: crate::config::FixtureInputType::M3u,
            stalker: &crate::config::FixtureStalker::default(),
            failover_inputs: &[],
            failover_runtime: None,
            managed_channels: &[],
            target_managed_channels: &[],
            epg_sources: &guides,
            radio: None,
            tv: None,
        };
        let source = render_sources(
            "run",
            "127.0.0.1:9910".parse().unwrap(),
            &HashMap::new(),
            None,
            &crate::config::FixtureStreamOptions::default(),
            false,
            &plan,
        );
        assert!(
            source.contains("    epg:\n      sources:\n        - url: 'http://127.0.0.1:9911/guide.xmltv'\n"),
            "{source}"
        );
    }

    #[test]
    fn guide_sources_resolve_the_mock_url_placeholder() {
        let resolved = resolve_epg_sources(&["{mock_http_url}/guide.xmltv".to_owned()], Some("http://127.0.0.1:9911"));
        assert_eq!(resolved, ["http://127.0.0.1:9911/guide.xmltv"]);
        let kept = resolve_epg_sources(&["{mock_http_url}/guide.xmltv".to_owned()], None);
        assert_eq!(kept, ["{mock_http_url}/guide.xmltv"]);
    }

    #[test]
    fn a_channel_carries_its_catalog_name_group_and_tvg_id() {
        let channels = HashMap::from([(
            "nfl".to_owned(),
            Channel {
                origin_marker: 21,
                protocol: "mpeg_ts".to_owned(),
                name: Some("NFL 01: Detroit Lions vs Kansas City Chiefs".to_owned()),
                group: Some("Sports".to_owned()),
                tvg_id: Some("nfl-01".to_owned()),
            },
        )]);
        let entries = catalog_entries(&channels);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["marker"], 21);
        assert_eq!(entries[0]["name"], "NFL 01: Detroit Lions vs Kansas City Chiefs");
        assert_eq!(entries[0]["group"], "Sports");
        assert_eq!(entries[0]["tvg_id"], "nfl-01");
    }

    #[test]
    fn a_channel_without_metadata_keeps_the_legacy_catalog_entry() {
        let channels = HashMap::from([(
            "plain".to_owned(),
            Channel { origin_marker: 17, protocol: "mpeg_ts".to_owned(), name: None, group: None, tvg_id: None },
        )]);
        let entries = catalog_entries(&channels);
        assert_eq!(entries[0]["name"], "Test channel 17");
        assert_eq!(entries[0]["group"], "");
        assert_eq!(entries[0]["tvg_id"], "test-17");
    }

    #[test]
    fn mock_bodies_render_their_tokens_from_the_scenario_clock() {
        let body = r#"{"date":"{{now_plus_hours:8}}","day":"{{now_date}}","later":"{{now_date_plus_days:2}}","xmltv":"{{now_xmltv_plus_hours:8}}"}"#;
        let rendered = render_mock_template(body, Some(1_795_953_600)).expect("the tokens render");
        assert!(rendered.contains(r#""date":"2026-11-29T20:00:00Z""#), "{rendered}");
        assert!(rendered.contains(r#""day":"20261129""#), "{rendered}");
        assert!(rendered.contains(r#""later":"20261201""#), "{rendered}");
        assert!(rendered.contains(r#""xmltv":"20261129200000 +0000""#), "{rendered}");
    }

    #[test]
    fn a_mock_body_with_a_token_and_no_clock_is_a_configuration_error() {
        let error = render_mock_template("{{now_date}}", None).expect_err("a clock is required");
        assert!(matches!(&error, TestkitError::Configuration(message) if message.contains("now_unix")), "{error}");
    }

    #[test]
    fn the_plugin_block_names_the_directory_and_every_entry() -> Result<(), TestkitError> {
        let directory = tempfile::tempdir()?;
        std::fs::create_dir_all(directory.path().join("demo"))?;
        std::fs::write(directory.path().join("demo/plugin.wasm"), b"\0asm")?;
        let plugins = FixturePlugins {
            directory: directory.path().to_string_lossy().into_owned(),
            batch_size: Some(2),
            entries: vec![crate::config::FixturePluginEntry {
                id: "demo".to_owned(),
                enabled: true,
                settings: serde_json::json!({"espn_base_url": "{mock_http_url}", "leagues": ["nfl"]}),
            }],
        };
        let block = render_plugins(&plugins, Some("http://127.0.0.1:5555"))?;
        assert!(block.starts_with("plugins:\n  enabled: true\n"), "{block}");
        assert!(block.contains("\n  batch_size: 2\n  plugins:\n"), "{block}");
        assert!(block.contains("    - id: 'demo'\n      enabled: true\n"), "{block}");
        assert!(block.contains(r#"{"espn_base_url":"http://127.0.0.1:5555","leagues":["nfl"]}"#), "{block}");
        Ok(())
    }

    #[test]
    fn a_plugin_that_is_not_staged_is_a_configuration_error() {
        let directory = tempfile::tempdir().unwrap();
        let plugins = FixturePlugins {
            directory: directory.path().to_string_lossy().into_owned(),
            batch_size: None,
            entries: vec![crate::config::FixturePluginEntry {
                id: "missing".to_owned(),
                enabled: true,
                settings: serde_json::json!({}),
            }],
        };
        let error = render_plugins(&plugins, None).expect_err("an unstaged plugin is refused");
        assert!(matches!(&error, TestkitError::Configuration(message) if message.contains("make plugins")), "{error}");
    }

    #[test]
    fn render_sources_includes_xtream_output_when_requested() {
        let opts = crate::config::FixtureStreamOptions::default();
        let source =
            render_sources("run", "127.0.0.1:9910".parse().unwrap(), &HashMap::new(), None, &opts, true, &m3u_input());
        assert!(source.contains("type: xtream"));
    }

    #[test]
    fn render_sources_omits_xtream_output_by_default() {
        let opts = crate::config::FixtureStreamOptions::default();
        let source =
            render_sources("run", "127.0.0.1:9910".parse().unwrap(), &HashMap::new(), None, &opts, false, &m3u_input());
        assert!(!source.contains("type: xtream"));
        assert!(source.contains("mpeg_ts: true"));
    }

    fn fixture_paths_for_tests() -> Result<FixturePaths, TestkitError> {
        FixturePaths::create(
            "extra-files-run",
            "127.0.0.1:9910".parse::<SocketAddr>().map_err(|error| TestkitError::Configuration(error.to_string()))?,
            "127.0.0.1:8901".parse::<SocketAddr>().map_err(|error| TestkitError::Configuration(error.to_string()))?,
            None,
            &HashMap::new(),
            &crate::config::FixtureStreamOptions::default(),
            false,
            &m3u_input(),
            None,
            None,
            true,
        )
    }

    #[test]
    fn bootstrap_copies_extra_config_files() -> Result<(), TestkitError> {
        let source_root = tempfile::tempdir()?;
        std::fs::create_dir_all(source_root.path().join("fixtures"))?;
        std::fs::write(source_root.path().join("fixtures/override.yml"), "version: 1\ntargets: []\n")?;
        let paths = fixture_paths_for_tests()?;
        let files = [ExtraConfigFile {
            source: "fixtures/override.yml".to_owned(),
            destination: "failover.d/testkit.yml".to_owned(),
        }];

        paths.copy_extra_config_files(&files, source_root.path())?;

        let copied = std::fs::read_to_string(paths.root.join("failover.d/testkit.yml"))?;
        assert_eq!(copied, "version: 1\ntargets: []\n");
        Ok(())
    }

    #[test]
    fn fixture_paths_renders_failover_groups_runtime_config() -> Result<(), TestkitError> {
        let plan = FixtureInputPlan {
            input_type: crate::config::FixtureInputType::M3u,
            stalker: &crate::config::FixtureStalker::default(),
            failover_inputs: &["input-a".to_owned(), "input-b".to_owned()],
            failover_runtime: Some(FixtureFailoverGroupsRuntime {
                stable_after_secs: Some(3),
                same_source_retries: Some(1),
            }),
            managed_channels: &[],
            target_managed_channels: &[],
            epg_sources: &[],
            radio: None,
            tv: None,
        };
        let paths = FixturePaths::create(
            "failover-runtime-run",
            "127.0.0.1:9910".parse::<SocketAddr>().map_err(|error| TestkitError::Configuration(error.to_string()))?,
            "127.0.0.1:8901".parse::<SocketAddr>().map_err(|error| TestkitError::Configuration(error.to_string()))?,
            None,
            &HashMap::new(),
            &crate::config::FixtureStreamOptions::default(),
            false,
            &plan,
            None,
            None,
            true,
        )?;
        let content = std::fs::read_to_string(&paths.config_file)?;
        assert!(content.contains("failover_groups:\n  failover:\n    stable_after_secs: 3\n    same_source_retries: 1"));
        Ok(())
    }

    #[test]
    fn extra_config_files_cannot_leave_the_config_directory() -> Result<(), TestkitError> {
        let source_root = tempfile::tempdir()?;
        std::fs::write(source_root.path().join("override.yml"), "version: 1\n")?;
        let paths = fixture_paths_for_tests()?;
        for destination in ["../escape.yml", "/tmp/escape.yml", ""] {
            let files = [ExtraConfigFile { source: "override.yml".to_owned(), destination: destination.to_owned() }];
            assert!(
                paths.copy_extra_config_files(&files, source_root.path()).is_err(),
                "destination {destination:?} must be rejected"
            );
        }
        Ok(())
    }

    #[test]
    fn extra_config_file_sources_cannot_leave_the_scenario_directory() -> Result<(), TestkitError> {
        let source_root = tempfile::tempdir()?;
        let paths = fixture_paths_for_tests()?;
        for source in ["../escape.yml", "/etc/hostname", ""] {
            let files = [ExtraConfigFile { source: source.to_owned(), destination: "failover.d/a.yml".to_owned() }];
            assert!(
                paths.copy_extra_config_files(&files, source_root.path()).is_err(),
                "source {source:?} must be rejected"
            );
        }
        Ok(())
    }

    #[test]
    fn missing_extra_config_file_source_is_a_configuration_error() -> Result<(), TestkitError> {
        let source_root = tempfile::tempdir()?;
        let paths = fixture_paths_for_tests()?;
        let files = [ExtraConfigFile { source: "absent.yml".to_owned(), destination: "failover.d/a.yml".to_owned() }];
        assert!(matches!(
            paths.copy_extra_config_files(&files, source_root.path()),
            Err(TestkitError::Configuration(message)) if message.contains("absent.yml")
        ));
        Ok(())
    }

    #[test]
    fn failover_inputs_render_one_member_account_input_each_and_enable_the_target() {
        let names = ["input-a".to_owned(), "input-b".to_owned()];
        let plan = FixtureInputPlan {
            input_type: crate::config::FixtureInputType::M3u,
            stalker: &crate::config::FixtureStalker::default(),
            failover_inputs: &names,
            failover_runtime: None,
            managed_channels: &[],
            target_managed_channels: &[],
            epg_sources: &[],
            radio: None,
            tv: None,
        };
        let source = render_sources(
            "run",
            "127.0.0.1:9910".parse().unwrap(),
            &HashMap::new(),
            None,
            &crate::config::FixtureStreamOptions::default(),
            false,
            &plan,
        );

        assert!(source.contains("  - name: 'input-a'\n    type: m3u\n"), "{source}");
        assert!(source.contains("account=input-a&failover_member=true"), "{source}");
        assert!(source.contains("account=input-b&failover_member=true"), "{source}");
        assert!(source.contains("  - inputs:\n      - 'input-a'\n      - 'input-b'\n    targets:"), "{source}");
        assert!(source.contains("failover_groups:\n            enabled: true\n"), "{source}");
        assert!(!source.contains("testkit-origin"), "{source}");
    }

    #[test]
    fn single_input_fixture_keeps_failover_groups_off() {
        let source = render_sources(
            "run",
            "127.0.0.1:9910".parse().unwrap(),
            &HashMap::new(),
            None,
            &crate::config::FixtureStreamOptions::default(),
            false,
            &m3u_input(),
        );
        assert!(source.contains("      - testkit-origin\n"), "{source}");
        assert!(!source.contains("failover_groups"), "{source}");
    }

    #[test]
    fn render_config_user_ui_enabled_override() -> Result<(), TestkitError> {
        let dummy_addr = SocketAddr::from(([127, 0, 0, 1], 8901));
        let path = Path::new("/tmp");

        let mut policy = PolicyContract { player_api: Some(true), ..Default::default() };
        let cfg = render_config(dummy_addr, path, path, path, path, path, Some(&policy), None, None, true, None, None)?;
        assert!(cfg.contains("web_ui:\n  enabled: true\n  user_ui_enabled: true\n"));

        policy.user_ui_enabled = Some(false);
        let cfg = render_config(dummy_addr, path, path, path, path, path, Some(&policy), None, None, true, None, None)?;
        assert!(cfg.contains("web_ui:\n  enabled: true\n  user_ui_enabled: false\n"));

        policy.player_api = None;
        policy.user_ui_enabled = Some(true);
        let cfg = render_config(dummy_addr, path, path, path, path, path, Some(&policy), None, None, true, None, None)?;
        assert!(cfg.contains("web_ui:\n  enabled: true\n  user_ui_enabled: true\n"));
        Ok(())
    }

    #[test]
    fn render_config_player_api_enabled_present_only_when_set() -> Result<(), TestkitError> {
        let dummy_addr = SocketAddr::from(([127, 0, 0, 1], 8901));
        let path = Path::new("/tmp");

        let mut policy = PolicyContract { player_api: Some(true), ..Default::default() };
        let cfg = render_config(dummy_addr, path, path, path, path, path, Some(&policy), None, None, true, None, None)?;
        assert!(!cfg.contains("player_api_enabled"));

        policy.player_api_enabled = Some(true);
        let cfg = render_config(dummy_addr, path, path, path, path, path, Some(&policy), None, None, true, None, None)?;
        assert!(cfg.contains("web_ui:\n  enabled: true\n  user_ui_enabled: true\n  player_api_enabled: true\n"));

        policy.player_api_enabled = Some(false);
        let cfg = render_config(dummy_addr, path, path, path, path, path, Some(&policy), None, None, true, None, None)?;
        assert!(cfg.contains("web_ui:\n  enabled: true\n  user_ui_enabled: true\n  player_api_enabled: false\n"));
        Ok(())
    }

    #[test]
    fn render_api_proxy_renders_api_enabled_and_valid_yaml() -> Result<(), TestkitError> {
        let dummy_addr = SocketAddr::from(([127, 0, 0, 1], 8901));
        let policy = PolicyContract {
            users: HashMap::from([(
                "viewer".to_owned(),
                crate::config::UserPolicy {
                    max_connections: 1,
                    soft_connections: 0,
                    filter: None,
                    ui_enabled: Some(false),
                    player_features: Some(crate::config::UserPlayerFeatures {
                        api_enabled: Some(true),
                        ..Default::default()
                    }),
                },
            )]),
            player_api: Some(true),
            ..Default::default()
        };
        let proxy = render_api_proxy(dummy_addr, Some(&policy));
        assert!(proxy.contains("        ui_enabled: false\n"));
        assert!(proxy.contains("        player_features:\n          api_enabled: true\n"));
        let _: serde_json::Value =
            serde_saphyr::from_str(&proxy).map_err(|e| TestkitError::Configuration(e.to_string()))?;
        Ok(())
    }

    #[test]
    fn generate_radio_media_uses_fixed_filenames_for_arbitrary_artist_and_title() -> Result<(), TestkitError> {
        if !ffmpeg_available() {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let radio = RadioConfig {
            station_name: "Test Radio".to_owned(),
            artist: "AC/DC".to_owned(),
            title: "/Escape".to_owned(),
        };
        generate_radio_media(dir.path(), &radio)?;
        assert!(dir.path().join("track-1.wav").is_file());
        assert!(dir.path().join("track-2.wav").is_file());
        let mut names = std::fs::read_dir(dir.path())?
            .map(|entry| entry.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<Result<Vec<_>, _>>()?;
        names.sort();
        assert_eq!(names, vec!["track-1.wav", "track-2.wav"]);
        Ok(())
    }
}
