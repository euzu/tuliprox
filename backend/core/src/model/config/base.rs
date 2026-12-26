use crate::{
    model::{
        macros, ConfigApi, ConfigInput, HdHomeRunConfig, HdHomeRunFlags, IpCheckConfig, LibraryConfig, LogConfig,
        McpConfig, MessagingConfig, MetadataUpdateConfig, NamedProxyConfig, PluginsConfig, ProxyAssignments,
        ProxyConfig, ProxySelection, RecordingConfig, ReverseProxyConfig, ReverseProxyDisabledHeaderConfig,
        ScheduleConfig, SourcesConfig, SubsonicConfig, VideoConfig, WebPlayerConfig, WebUiConfig,
    },
    utils,
    utils::get_default_path_for_home,
};
use log::{error, info};
use path_clean::PathClean;
use shared::{
    defaults::{
        default_grace_period_millis, default_grace_period_timeout_secs, DEFAULT_BACKUP_DIR, DEFAULT_CACHE_DIR,
        DEFAULT_RECORDING_DIR, DEFAULT_STORAGE_DIR, DEFAULT_STORAGE_TEMP_DIR, DEFAULT_USER_CONFIG_DIR,
    },
    error::TuliproxError,
    foundation::{get_filter, Filter},
    model::{ConfigDto, FailoverGroupsConfig, GeoIpUnavailablePolicy, HdHomeRunDeviceOverview, PatternTemplate},
    utils::set_sanitize_sensitive_info,
};
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    sync::Arc,
};

fn create_directories(cfg: &Config, temp_path: &Path) {
    // Collect the paths into a vector.
    let paths_strings = [
        Some(cfg.storage_dir.clone()),
        cfg.backup_dir.clone(),
        cfg.user_config_dir.clone(),
        cfg.video.as_ref().and_then(|video| video.recording.as_ref()).map(|recording| recording.directory.clone()),
        cfg.reverse_proxy
            .as_ref()
            .and_then(|r| r.cache.as_ref().and_then(|c| if c.enabled { Some(c.directory.clone()) } else { None })),
        cfg.metadata_update.as_ref().map(|m| m.cache_path.clone()),
    ];

    let mut paths: Vec<PathBuf> = paths_strings
        .iter()
        .filter_map(|opt| opt.as_ref()) // Get rid of the `Option`
        .map(PathBuf::from)
        .collect();
    paths.push(temp_path.to_path_buf());

    // Iterate over the paths, filter out `None` values, and process the `Some(path)` values.
    for path in &paths {
        if !path.exists() {
            // Create the directory tree if it doesn't exist
            let path_value = path.to_str().unwrap_or("?");
            if let Err(e) = std::fs::create_dir_all(path) {
                error!("Failed to create directory {path_value}: {e}");
            } else {
                info!("Created directory: {path_value}");
            }
        }
    }
}

#[derive(Clone, Copy)]
pub struct GracePeriodOptions {
    pub period_millis: u64,
    pub timeout_secs: u64,
    pub hold_stream: bool,
}

impl Default for GracePeriodOptions {
    fn default() -> Self {
        Self {
            period_millis: default_grace_period_millis(),
            timeout_secs: default_grace_period_timeout_secs(),
            hold_stream: true,
        }
    }
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Default)]
pub struct Config {
    pub process_parallel: bool,
    pub api: ConfigApi,
    pub storage_dir: String,
    pub default_user_agent: Option<String>,
    pub backup_dir: Option<String>,
    pub user_config_dir: Option<String>,
    pub mapping_path: Option<String>,
    pub template_path: Option<String>,
    pub failover_path: Option<String>,
    pub custom_stream_response_path: Option<String>,
    pub custom_stream_response_timeout_secs: u32,
    pub custom_stream_response_enabled: bool,
    pub custom_stream_response_error_status: u16,
    pub video: Option<VideoConfig>,
    pub metadata_update: Option<MetadataUpdateConfig>,
    pub schedules: Option<Vec<ScheduleConfig>>,
    pub log: Option<LogConfig>,
    pub user_access_control: bool,
    pub connect_timeout_secs: u32,
    pub interner_gc_interval_secs: u32,
    /// Buffer depth of the in-process event broadcast channel.
    ///
    /// A subscriber that falls this many events behind is told it lagged and
    /// resumes from the newest event, having missed the gap. The old fixed
    /// depth of 10 was routinely outrun by playlist-update progress ticks.
    pub event_channel_capacity: u32,
    pub interner_gc_min_pool_size: u32,
    pub sleep_timer_mins: Option<u32>,
    pub update_on_boot: bool,
    pub config_hot_reload: bool,
    pub disk_based_processing: bool,
    /// Inverse of `auto_write_config_files`, so the derived default keeps automatic writes on.
    pub config_auto_write_disabled: bool,
    pub accept_insecure_ssl_certificates: bool,
    pub web_ui: Option<WebUiConfig>,
    pub messaging: Option<MessagingConfig>,
    pub reverse_proxy: Option<ReverseProxyConfig>,
    pub hdhomerun: Option<HdHomeRunConfig>,
    pub proxy: Option<ProxyConfig>,
    pub proxies: Vec<NamedProxyConfig>,
    pub ipcheck: Option<IpCheckConfig>,
    pub library: Option<LibraryConfig>,
    pub failover_groups: FailoverGroupsConfig,
    pub mcp: Option<McpConfig>,
    pub plugins: Option<PluginsConfig>,
    /// Background job queues. The wire type is used as is: every field is a plain
    /// limit, and the queue itself converts it into its settings.
    pub jobs: shared::model::JobsConfigDto,
    pub subsonic: Option<SubsonicConfig>,
    pub web_player: Option<WebPlayerConfig>,
}

/// Resolve a configured recording directory the way `Config::prepare` does:
/// blank means the default directory under `home_path`, relative paths are
/// joined onto `home_path`, absolute paths are kept.
///
/// Anything comparing a raw configured directory against the running one
/// must resolve it first, or an untouched relative path reads as a change.
pub fn resolve_recording_directory(directory: &str, home_path: &str) -> String {
    let resolved = if directory.trim().is_empty() {
        get_default_path_for_home(Path::new(home_path), DEFAULT_RECORDING_DIR)
    } else {
        let path = PathBuf::from(directory);
        if path.is_relative() {
            PathBuf::from(home_path).join(path)
        } else {
            return directory.to_string();
        }
    };
    resolved.clean().to_string_lossy().to_string()
}

/// Resolve a configured storage directory the way `Config::prepare` does:
/// blank means the default directory under `home_path`, relative paths are
/// joined onto `home_path`, absolute paths are kept. The caller applies
/// `resolve_directory_path` when it needs the created and canonicalized
/// directory, like `prepare_directories` does.
pub fn resolve_storage_directory(directory: &str, home_path: &str) -> String {
    let raw = directory.trim();
    if raw.is_empty() {
        return get_default_path_for_home(Path::new(home_path), DEFAULT_STORAGE_DIR)
            .clean()
            .to_string_lossy()
            .to_string();
    }
    let path = PathBuf::from(raw);
    if path.is_relative() {
        PathBuf::from(home_path).join(path).clean().to_string_lossy().to_string()
    } else {
        raw.to_string()
    }
}

/// The filters of the main config. They use the templates, which are read after it and can change without it.
#[derive(Debug, Clone, Default)]
pub struct ConfigFilters {
    /// `reverse_proxy.stream_history.filter`
    pub history: Option<Filter>,
    /// `web_player.progress_filter`
    pub progress: Option<Arc<Filter>>,
}

fn compile_config_filter(
    name: &str,
    text: Option<&str>,
    templates: Option<&[PatternTemplate]>,
) -> Result<Option<Filter>, TuliproxError> {
    text.filter(|text| !text.trim().is_empty())
        .map(|text| {
            // Terms that call a plugin are refused here: nothing may wait for a plugin while a stream starts.
            get_filter(text, templates).map_err(|err| TuliproxError::ConfigBase(format!("Invalid `{name}`: {err}")))
        })
        .transpose()
}

impl Config {
    fn filter_texts(&self) -> (Option<&str>, Option<&str>) {
        let history = self.reverse_proxy.as_ref().and_then(|proxy| proxy.stream_history.as_ref());
        let web_player = self.web_player.as_ref();
        (
            history.and_then(|history| history.filter_text.as_deref()),
            web_player.and_then(|player| player.progress_filter_text.as_deref()),
        )
    }

    /// Replaces `${env:VAR}` in the filter texts. A config read from the file has them replaced already, one
    /// that the Web UI sends has not.
    pub fn resolve_filter_texts(&mut self) {
        let history = self.reverse_proxy.as_mut().and_then(|proxy| proxy.stream_history.as_mut());
        let history = history.and_then(|history| history.filter_text.as_mut());
        let progress = self.web_player.as_mut().and_then(|player| player.progress_filter_text.as_mut());
        for text in [history, progress].into_iter().flatten() {
            *text = utils::resolve_env_var(text);
        }
    }

    pub fn has_filters(&self) -> bool { self.filter_texts() != (None, None) }

    pub fn compile_filters(&self, templates: Option<&[PatternTemplate]>) -> Result<ConfigFilters, TuliproxError> {
        let (history, progress) = self.filter_texts();
        Ok(ConfigFilters {
            history: compile_config_filter("reverse_proxy.stream_history.filter", history, templates)?,
            progress: compile_config_filter("web_player.progress_filter", progress, templates)?.map(Arc::new),
        })
    }

    pub fn set_filters(&mut self, filters: ConfigFilters) {
        if let Some(history) = self.reverse_proxy.as_mut().and_then(|proxy| proxy.stream_history.as_mut()) {
            history.filter = filters.history;
        }
        if let Some(web_player) = self.web_player.as_mut() {
            web_player.progress_filter = filters.progress;
        }
    }

    /// Takes over the filters of a checked config, everything else stays.
    pub fn copy_filters_from(&mut self, saved: &Self) {
        if let Some(history) = self.reverse_proxy.as_mut().and_then(|proxy| proxy.stream_history.as_mut()) {
            let saved = saved.reverse_proxy.as_ref().and_then(|proxy| proxy.stream_history.as_ref());
            history.filter_text = saved.and_then(|saved| saved.filter_text.clone());
            history.filter = saved.and_then(|saved| saved.filter.clone());
        }
        let saved = saved.web_player.as_ref();
        if self.web_player.is_none() && saved.is_some_and(|saved| saved.progress_filter.is_some()) {
            self.web_player = Some(WebPlayerConfig::default());
        }
        if let Some(web_player) = self.web_player.as_mut() {
            web_player.progress_filter_text = saved.and_then(|saved| saved.progress_filter_text.clone());
            web_player.progress_filter = saved.and_then(|saved| saved.progress_filter.clone());
        }
    }

    pub fn replace_xtream_rating(&self) -> bool {
        self.metadata_update.as_ref().is_some_and(|update| update.imdb.replace_rating)
    }

    /// Lead time in days for provider and user expiry warnings, with the
    /// default applied when `messaging.expiry` is absent.
    #[must_use]
    pub fn expiry_warn_days(&self) -> u32 {
        self.messaging.as_ref().map_or_else(shared::defaults::default_expiry_warn_days, |m| m.expiry_config().warn_days)
    }

    pub fn recording(&self) -> Option<&RecordingConfig> {
        self.video.as_ref().and_then(|video| video.recording.as_ref())
    }

    fn lexical_normalize(path: &Path) -> PathBuf { path.components().collect::<PathBuf>() }

    fn normalize_storage_path(
        raw_storage_dir: &str,
        storage_dir: &str,
        input: &str,
        default_dir: &str,
    ) -> Option<PathBuf> {
        let trimmed_input = input.trim();
        if trimmed_input.is_empty() {
            return Some(PathBuf::from(storage_dir).join(default_dir));
        }

        let input_path = PathBuf::from(trimmed_input);
        if input_path.is_absolute() {
            return None;
        }

        let mut normalized_relative = Self::lexical_normalize(&input_path);
        let trimmed_raw_storage = raw_storage_dir.trim();
        if !trimmed_raw_storage.is_empty() {
            let raw_path = PathBuf::from(trimmed_raw_storage);
            if raw_path.is_relative() {
                let normalized_raw = Self::lexical_normalize(&raw_path);
                if normalized_raw.components().next().is_some() {
                    while normalized_relative.starts_with(&normalized_raw) {
                        match normalized_relative.strip_prefix(&normalized_raw) {
                            Ok(stripped) => {
                                normalized_relative = Self::lexical_normalize(stripped);
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
        }

        Some(PathBuf::from(storage_dir).join(normalized_relative))
    }

    pub fn prepare(&mut self, config_path: &str, home_path: &str) -> Result<(), TuliproxError> {
        if let Some(subsonic) = self.subsonic.as_ref() {
            subsonic.prepare()?;
        }
        if let Some(web_player) = self.web_player.as_ref() {
            web_player.prepare()?;
        }
        self.prepare_directories(home_path);
        if let Some(ref mut webui) = &mut self.web_ui {
            webui.prepare(config_path)?;
        }

        if let Some(library) = self.library.as_mut() {
            library.prepare(&self.storage_dir)?;
        }

        if let Some(metadata_update) = self.metadata_update.as_mut() {
            let meta_path = PathBuf::from(&metadata_update.cache_path);
            let meta_path =
                if meta_path.is_relative() { PathBuf::from(&self.storage_dir).join(meta_path) } else { meta_path };
            metadata_update.cache_path = meta_path.to_string_lossy().to_string();
        }

        if let Some(messaging) = self.messaging.as_mut() {
            messaging.prepare(config_path);
        }

        if let Some(plugins) = self.plugins.as_mut() {
            plugins.prepare(config_path)?;
        }

        if let Some(recording) = self.video.as_mut().and_then(|video| video.recording.as_mut()) {
            recording.directory = resolve_recording_directory(&recording.directory, home_path);
        }

        if let Some(proxy) = &self.proxy {
            shared::model::validate_proxy_url(&proxy.url)?;
        }

        let mut seen_proxy_names = std::collections::HashSet::with_capacity(self.proxies.len());
        for named in &self.proxies {
            let trimmed = named.name.trim();
            if trimmed.is_empty() {
                return Err(TuliproxError::ConfigProxy("Proxy name missing".to_string()));
            }
            if trimmed.eq_ignore_ascii_case("default") {
                return Err(TuliproxError::ConfigProxy(format!("Proxy name '{trimmed}' is reserved")));
            }
            if !seen_proxy_names.insert(trimmed) {
                return Err(TuliproxError::ConfigProxy(format!("Duplicate proxy name '{trimmed}'")));
            }
            if named.direct && named.proxy.is_some() {
                return Err(TuliproxError::ConfigProxy(format!("Proxy '{trimmed}' is direct and must not set a url")));
            }
            if !named.direct && named.proxy.is_none() {
                return Err(TuliproxError::ConfigProxy(format!("Proxy '{trimmed}' requires a url")));
            }
            if let Some(proxy) = &named.proxy {
                shared::model::validate_proxy_url(&proxy.url)
                    .map_err(|err| TuliproxError::ConfigProxy(format!("Proxy '{trimmed}': {}", err.message())))?;
            }
        }

        Ok(())
    }

    fn prepare_reverse_proxy_cache_dir(&mut self, raw_storage_dir: &str) {
        let Some(reverse_proxy) = self.reverse_proxy.as_mut() else {
            return;
        };
        let Some(cache) = reverse_proxy.cache.as_mut() else {
            return;
        };
        if !cache.enabled {
            return;
        }

        let normalized =
            Self::normalize_storage_path(raw_storage_dir, &self.storage_dir, &cache.directory, DEFAULT_CACHE_DIR)
                .unwrap_or_else(|| PathBuf::from(cache.directory.trim()));
        cache.directory = normalized.clean().to_string_lossy().to_string();
    }

    /// Resolves the directories of the config against the storage directory and the home path.
    pub fn prepare_directories(&mut self, home_path: &str) {
        let raw_storage_dir = self.storage_dir.trim().to_string();
        let storage_dir = resolve_storage_directory(&raw_storage_dir, home_path);
        self.storage_dir = utils::resolve_directory_path(&storage_dir);
        self.prepare_reverse_proxy_cache_dir(&raw_storage_dir);

        let storage_dir = self.storage_dir.clone();
        let normalize_optional_path = |value: Option<&str>, default_dir: &str| -> String {
            let configured = value.unwrap_or_default();
            let normalized = Self::normalize_storage_path(&raw_storage_dir, &storage_dir, configured, default_dir)
                .unwrap_or_else(|| PathBuf::from(configured.trim()));
            normalized.clean().to_string_lossy().to_string()
        };

        self.backup_dir = Some(normalize_optional_path(self.backup_dir.as_deref(), DEFAULT_BACKUP_DIR));
        self.user_config_dir = Some(normalize_optional_path(self.user_config_dir.as_deref(), DEFAULT_USER_CONFIG_DIR));
        self.prepare_api_web_root(home_path);
    }

    pub fn get_backup_dir(&self) -> Cow<'_, str> {
        self.backup_dir.as_ref().map_or(Cow::Borrowed(DEFAULT_BACKUP_DIR), |v| Cow::Borrowed(v))
    }

    fn prepare_api_web_root(&mut self, home_path: &str) {
        let web_root = self.api.web_root.trim();
        if web_root.is_empty() {
            self.api.web_root = utils::get_default_web_root_path_for_home(Path::new(home_path)).display().to_string();
        } else {
            let web_root_path = PathBuf::from(web_root);
            let resolved = if web_root_path.is_absolute() {
                web_root_path
            } else {
                PathBuf::from(home_path).join(web_root_path).clean()
            };
            self.api.web_root = resolved.to_string_lossy().to_string();
        }
    }

    pub fn update_runtime(&self) {
        set_sanitize_sensitive_info(self.log.as_ref().is_none_or(|l| l.sanitize_sensitive_info));
        let trusted_proxies =
            self.reverse_proxy.as_ref().map_or_else(crate::model::TrustedProxyList::default, |proxy| {
                crate::model::TrustedProxyList::from_networks(proxy.trusted_proxies.clone())
            });
        crate::model::fingerprint::publish_trusted_proxies(trusted_proxies);
        let temp_path = PathBuf::from(&self.storage_dir).join(DEFAULT_STORAGE_TEMP_DIR);
        create_directories(self, &temp_path);
        // The override is process-global. Test runners disable it explicitly because
        // this crate is compiled without `cfg(test)` when used as a dependency.
        if std::env::var_os("TULIPROX_DISABLE_TEMP_DIR_OVERRIDE").is_none() {
            let _ = tempfile::env::override_temp_dir(&temp_path);
        }
    }

    pub fn get_hdhr_device_overview(&self) -> Option<HdHomeRunDeviceOverview> {
        self.hdhomerun.as_ref().map(|hdhr| HdHomeRunDeviceOverview {
            enabled: hdhr.flags.contains(HdHomeRunFlags::Enabled),
            devices: hdhr.devices.iter().map(|d| d.name.clone()).collect::<Vec<String>>(),
        })
    }

    pub fn is_geoip_enabled(&self) -> bool {
        self.reverse_proxy.as_ref().is_some_and(|r| r.geoip.as_ref().is_some_and(|g| g.enabled))
    }

    pub fn is_imdb_enabled(&self) -> bool { self.metadata_update.as_ref().is_some_and(|m| m.imdb.enabled) }

    pub fn get_geoip_unavailable_policy(&self) -> GeoIpUnavailablePolicy {
        self.reverse_proxy
            .as_ref()
            .and_then(|r| r.geoip.as_ref())
            .map_or(GeoIpUnavailablePolicy::Deny, |g| g.unavailable_policy)
    }

    pub fn get_disabled_headers(&self) -> Option<ReverseProxyDisabledHeaderConfig> {
        self.reverse_proxy.as_ref().and_then(|r| r.disabled_header.clone())
    }

    pub fn get_provider_affinity_ttl_secs(&self) -> u64 {
        self.reverse_proxy
            .as_ref()
            .and_then(|r| r.stream.as_ref())
            .map_or_else(shared::defaults::default_provider_affinity_ttl_secs, |s| s.provider_affinity_ttl_secs)
    }

    #[must_use]
    pub fn shared_burst_secs(&self) -> u64 {
        self.reverse_proxy
            .as_ref()
            .and_then(|reverse_proxy| reverse_proxy.stream.as_ref())
            .map_or_else(shared::defaults::default_shared_burst_secs, |stream| stream.shared_burst_secs)
    }

    /// The `shared_burst_secs` of a stream `input` delivers: the failover group value, then the
    /// input option, then the global value.
    #[must_use]
    pub fn resolve_shared_burst_secs(&self, group: Option<u64>, input: &ConfigInput) -> u64 {
        group
            .or_else(|| input.options.as_ref().and_then(|options| options.shared_burst_secs))
            .unwrap_or_else(|| self.shared_burst_secs())
    }

    pub fn get_hls_wrap_media_playlist(&self) -> bool {
        self.reverse_proxy.as_ref().and_then(|r| r.stream.as_ref()).is_none_or(|s| s.hls_wrap_media_playlist)
    }

    pub fn get_grace_options(&self) -> GracePeriodOptions {
        self.reverse_proxy.as_ref().and_then(|r| r.stream.as_ref()).map_or_else(GracePeriodOptions::default, |s| {
            GracePeriodOptions {
                period_millis: s.grace_period_millis,
                timeout_secs: s.grace_period_timeout_secs,
                hold_stream: s.grace_period_hold_stream,
            }
        })
    }

    pub fn find_proxy(&self, name: &str) -> Option<&ProxyConfig> {
        self.proxies.iter().find(|p| p.name.as_ref() == name).and_then(|p| p.proxy.as_ref())
    }

    /// Assignment maps of `proxies:`, checked against `sources`.
    ///
    /// Unknown names are an error while a configuration is loaded and only a warning
    /// while sources are reloaded.
    pub fn proxy_assignments(&self, sources: &SourcesConfig, strict: bool) -> Result<ProxyAssignments, TuliproxError> {
        ProxyAssignments::from_config(self, sources, strict)
    }

    pub fn resolve_proxy(&self, selection: &ProxySelection) -> Result<ResolvedProxy<'_>, TuliproxError> {
        match selection {
            ProxySelection::Default => Ok(self.proxy.as_ref().map_or(ResolvedProxy::Default, ResolvedProxy::Proxy)),
            ProxySelection::Direct => Ok(ResolvedProxy::Direct),
            ProxySelection::Named(name) => self
                .find_proxy(name.as_ref())
                .map(ResolvedProxy::Proxy)
                .ok_or_else(|| TuliproxError::ConfigProxy(format!("Unknown proxy '{name}'"))),
        }
    }
}

/// Outgoing proxy resolved for external tools such as `ffprobe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedProxy<'a> {
    /// Inherit process environment proxy settings when global `proxy:` is unset.
    Default,
    /// Explicitly bypass all proxies, including process environment variables.
    Direct,
    /// Route through the given proxy configuration.
    Proxy(&'a ProxyConfig),
}

macros::from_impl!(Config);

impl From<&ConfigDto> for Config {
    fn from(dto: &ConfigDto) -> Self {
        Config {
            process_parallel: dto.process_parallel,
            disk_based_processing: dto.disk_based_processing,
            api: ConfigApi::from(&dto.api),
            storage_dir: dto.storage_dir.clone().unwrap_or_default(),
            default_user_agent: dto.default_user_agent.clone(),
            backup_dir: dto.backup_dir.clone(),
            user_config_dir: dto.user_config_dir.clone(),
            mapping_path: dto.mapping_path.clone(),
            template_path: dto.template_path.clone(),
            failover_path: dto.failover_path.clone(),
            custom_stream_response_path: dto.custom_stream_response_path.clone(),
            custom_stream_response_timeout_secs: dto.custom_stream_response_timeout_secs,
            custom_stream_response_enabled: dto.custom_stream_response_enabled,
            custom_stream_response_error_status: dto.custom_stream_response_error_status,
            video: dto.video.as_ref().map(Into::into),
            metadata_update: dto.metadata_update.as_ref().map(Into::into),
            schedules: dto.schedules.as_ref().map(|s| s.iter().map(Into::into).collect()),
            log: dto.log.as_ref().map(Into::into),
            user_access_control: dto.user_access_control,
            connect_timeout_secs: dto.connect_timeout_secs,
            interner_gc_interval_secs: dto.interner_gc_interval_secs,
            event_channel_capacity: dto.event_channel_capacity,
            interner_gc_min_pool_size: dto.interner_gc_min_pool_size,
            sleep_timer_mins: dto.sleep_timer_mins,
            update_on_boot: dto.update_on_boot,
            config_hot_reload: dto.config_hot_reload,
            config_auto_write_disabled: !dto.auto_write_config_files,
            accept_insecure_ssl_certificates: dto.accept_insecure_ssl_certificates,
            web_ui: dto.web_ui.as_ref().map(Into::into),
            messaging: dto.messaging.as_ref().map(Into::into),
            reverse_proxy: dto.reverse_proxy.as_ref().map(Into::into),
            hdhomerun: dto.hdhomerun.as_ref().map(Into::into),
            proxy: dto.proxy.as_ref().map(Into::into),
            proxies: dto.proxies.as_ref().map(|list| list.iter().map(Into::into).collect()).unwrap_or_default(),
            ipcheck: dto.ipcheck.as_ref().map(Into::into),
            library: dto.library.as_ref().map(Into::into),
            failover_groups: dto.failover_groups.clone().unwrap_or_default(),
            mcp: dto.mcp.as_ref().map(Into::into),
            plugins: dto.plugins.as_ref().map(Into::into),
            jobs: dto.jobs.clone().unwrap_or_default(),
            subsonic: dto.subsonic.as_ref().map(Into::into),
            web_player: dto.web_player.as_ref().map(Into::into),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{resolve_recording_directory, resolve_storage_directory, Config, NamedProxyConfig, ProxyConfig};
    use crate::model::{ConfigInput, ConfigInputOptions};
    use shared::model::{ConfigDto, GeoIpUnavailablePolicy, RecordingConfigDto, VideoConfigDto};
    use std::sync::Arc;
    use tempfile::tempdir;

    #[test]
    fn untouched_recording_directory_resolves_to_the_prepared_one() {
        // A save that does not touch the directory sends the raw configured
        // value; it must equal what `prepare` put into the running config.
        for raw in ["", "  ", "recordings", "./data/recordings", "/srv/recordings"] {
            let dto = ConfigDto {
                video: Some(VideoConfigDto {
                    recording: Some(RecordingConfigDto { directory: Some(raw.to_string()), ..Default::default() }),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let mut config = Config::from(&dto);
            config.prepare("/home/tp/config", "/home/tp").expect("prepare");
            let prepared = config.video.and_then(|video| video.recording).expect("recording").directory;
            assert_eq!(resolve_recording_directory(raw, "/home/tp"), prepared, "raw directory {raw:?}");
        }
    }

    #[test]
    fn create_directories_creates_the_nested_trees_inside_the_temp_dir() {
        let dir = tempdir().expect("temp dir");
        let storage = dir.path().join("nested").join("storage");
        let backup = dir.path().join("backup");
        let user_config = dir.path().join("user-config");
        let temp_path = storage.join("temp");
        let config = Config {
            storage_dir: storage.to_string_lossy().into_owned(),
            backup_dir: Some(backup.to_string_lossy().into_owned()),
            user_config_dir: Some(user_config.to_string_lossy().into_owned()),
            video: None,
            reverse_proxy: None,
            metadata_update: None,
            ..Default::default()
        };
        super::create_directories(&config, &temp_path);
        assert!(storage.is_dir(), "the nested storage directory is created");
        assert!(backup.is_dir(), "the backup directory is created");
        assert!(user_config.is_dir(), "the user config directory is created");
        assert!(temp_path.is_dir(), "the temp directory is created");
    }

    #[test]
    fn storage_directory_resolves_with_the_startup_rules() {
        let default_dir = format!("/home/tp/{}", super::DEFAULT_STORAGE_DIR);
        assert_eq!(resolve_storage_directory("", "/home/tp"), default_dir, "blank means the default directory");
        assert_eq!(resolve_storage_directory("  ", "/home/tp"), default_dir, "whitespace means the default directory");
        assert_eq!(
            resolve_storage_directory("storage", "/home/tp"),
            "/home/tp/storage",
            "relative joins the home path"
        );
        assert_eq!(
            resolve_storage_directory("./data/storage", "/home/tp"),
            "/home/tp/data/storage",
            "a relative path is cleaned under the home path"
        );
        assert_eq!(resolve_storage_directory("/srv/storage", "/home/tp"), "/srv/storage", "absolute paths are kept");
    }

    #[test]
    fn prepare_resolves_relative_web_root_from_home_path() {
        let temp_dir = tempdir().expect("failed to create temp directory");
        let home_path = temp_dir.path().join("home");
        let config_path = temp_dir.path().join("config");

        let mut config = Config { storage_dir: "data".to_string(), ..Default::default() };
        config.api.web_root = "./web".to_string();

        config
            .prepare(config_path.to_string_lossy().as_ref(), home_path.to_string_lossy().as_ref())
            .expect("prepare should succeed");

        assert_eq!(config.api.web_root, home_path.join("web").to_string_lossy());
    }

    #[test]
    fn prepare_keeps_absolute_web_root_unchanged() {
        let temp_dir = tempdir().expect("failed to create temp directory");
        let home_path = temp_dir.path().join("home");
        let config_path = temp_dir.path().join("config");
        let absolute_web_root = temp_dir.path().join("custom_web_root");

        let mut config = Config { storage_dir: "data".to_string(), ..Default::default() };
        config.api.web_root = absolute_web_root.to_string_lossy().to_string();

        config
            .prepare(config_path.to_string_lossy().as_ref(), home_path.to_string_lossy().as_ref())
            .expect("prepare should succeed");

        assert_eq!(config.api.web_root, absolute_web_root.to_string_lossy());
    }

    #[test]
    fn config_from_preserves_reverse_proxy_stream_history_settings() {
        let dto = ConfigDto {
            reverse_proxy: Some(shared::model::ReverseProxyConfigDto {
                resource_rewrite_disabled: false,
                rewrite_secret: "00112233445566778899aabbccddeeff".to_string(),
                stream_history: Some(shared::model::StreamHistoryConfigDto {
                    stream_history_enabled: true,
                    stream_history_batch_size: 64,
                    stream_history_retention_days: 14,
                    stream_history_directory: "/var/lib/tuliprox/history".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..ConfigDto::default()
        };

        let config = Config::from(&dto);

        let reverse_proxy = config.reverse_proxy.expect("reverse_proxy should exist");
        let stream_history = reverse_proxy.stream_history.expect("stream_history should exist");

        assert!(stream_history.stream_history_enabled);
        assert_eq!(stream_history.stream_history_batch_size, 64);
        assert_eq!(stream_history.stream_history_retention_days, 14);
        assert_eq!(stream_history.stream_history_directory, "/var/lib/tuliprox/history");
    }

    #[test]
    fn get_geoip_unavailable_policy_no_reverse_proxy_returns_deny() {
        let dto = ConfigDto::default();
        let config = Config::from(&dto);
        assert_eq!(config.get_geoip_unavailable_policy(), GeoIpUnavailablePolicy::Deny);
    }

    #[test]
    fn get_geoip_unavailable_policy_no_geoip_returns_deny() {
        let dto =
            ConfigDto { reverse_proxy: Some(shared::model::ReverseProxyConfigDto::default()), ..Default::default() };
        let config = Config::from(&dto);
        assert_eq!(config.get_geoip_unavailable_policy(), GeoIpUnavailablePolicy::Deny);
    }

    #[test]
    fn get_geoip_unavailable_policy_missing_field_returns_deny() {
        let dto = ConfigDto {
            reverse_proxy: Some(shared::model::ReverseProxyConfigDto {
                geoip: Some(shared::model::GeoIpConfigDto {
                    enabled: true,
                    url: "https://example.com/db.csv".to_string(),
                    ..shared::model::GeoIpConfigDto::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config::from(&dto);
        assert_eq!(config.get_geoip_unavailable_policy(), GeoIpUnavailablePolicy::Deny);
    }

    #[test]
    fn get_geoip_unavailable_policy_allow_returns_allow() {
        let dto = ConfigDto {
            reverse_proxy: Some(shared::model::ReverseProxyConfigDto {
                geoip: Some(shared::model::GeoIpConfigDto {
                    enabled: true,
                    url: "https://example.com/db.csv".to_string(),
                    unavailable_policy: GeoIpUnavailablePolicy::Allow,
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config::from(&dto);
        assert_eq!(config.get_geoip_unavailable_policy(), GeoIpUnavailablePolicy::Allow);
    }

    #[test]
    fn recording_runtime_config_from_video_dto() {
        let dto = ConfigDto {
            video: Some(VideoConfigDto {
                extensions: vec![".mp4".to_string()],
                web_search: Some("https://example.test/search".to_string()),
                recording: Some(RecordingConfigDto {
                    enabled: true,
                    directory: Some("/srv/recordings".to_string()),
                    ..RecordingConfigDto::default()
                }),
            }),
            ..ConfigDto::default()
        };
        let config = Config::from(&dto);
        let video = config.video.as_ref().expect("runtime config must expose video");
        let recording = video.recording.as_ref().expect("runtime config must expose recording");
        assert!(recording.enabled, "recording.enabled must round-trip from DTO");
        assert_eq!(recording.directory, "/srv/recordings");
        assert_eq!(video.extensions, [".mp4"]);
        assert_eq!(video.web_search.as_deref(), Some("https://example.test/search"));
    }

    #[test]
    fn shared_burst_secs_returns_configured_or_default() {
        let empty = Config::default();
        assert_eq!(empty.shared_burst_secs(), shared::defaults::default_shared_burst_secs());

        let with_default_stream = ConfigDto {
            reverse_proxy: Some(shared::model::ReverseProxyConfigDto {
                stream: Some(shared::model::StreamConfigDto::default()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config::from(&with_default_stream);
        assert_eq!(config.shared_burst_secs(), shared::defaults::default_shared_burst_secs());

        let custom = ConfigDto {
            reverse_proxy: Some(shared::model::ReverseProxyConfigDto {
                stream: Some(shared::model::StreamConfigDto { shared_burst_secs: 15, ..Default::default() }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config_custom = Config::from(&custom);
        assert_eq!(config_custom.shared_burst_secs(), 15);
    }

    #[test]
    fn shared_burst_secs_resolves_group_then_input_then_global() {
        let config = Config::from(&ConfigDto {
            reverse_proxy: Some(shared::model::ReverseProxyConfigDto {
                stream: Some(shared::model::StreamConfigDto { shared_burst_secs: 15, ..Default::default() }),
                ..Default::default()
            }),
            ..Default::default()
        });
        let input = |shared_burst_secs| ConfigInput {
            options: Some(ConfigInputOptions { shared_burst_secs, ..ConfigInputOptions::defaults().clone() }),
            ..ConfigInput::default()
        };
        for (group, input_secs, expected) in [
            (None, None, 15),
            (None, Some(7), 7),
            (None, Some(0), 0),
            (Some(4), None, 4),
            (Some(4), Some(7), 4),
            (Some(0), Some(7), 0),
        ] {
            assert_eq!(
                config.resolve_shared_burst_secs(group, &input(input_secs)),
                expected,
                "group {group:?}, input {input_secs:?}"
            );
        }
        assert_eq!(config.resolve_shared_burst_secs(None, &ConfigInput::default()), 15, "input without options");
    }

    #[test]
    fn prepare_rejects_invalid_global_proxy_url() {
        let temp_dir = tempdir().expect("temp dir");
        let mut config = Config {
            proxy: Some(ProxyConfig { url: "http://proxy.local:99999".to_string(), username: None, password: None }),
            ..Config::default()
        };
        let err = config
            .prepare(
                temp_dir.path().join("config.yml").to_string_lossy().as_ref(),
                temp_dir.path().to_string_lossy().as_ref(),
            )
            .expect_err("invalid global proxy url must be rejected");
        assert_eq!(err.message(), "Invalid proxy URL: invalid port number");
    }

    #[test]
    fn prepare_rejects_invalid_named_proxy_url() {
        let temp_dir = tempdir().expect("temp dir");
        let mut config = Config {
            proxies: vec![NamedProxyConfig {
                name: Arc::from("vpn"),
                direct: false,
                proxy: Some(ProxyConfig {
                    url: "ftp://alice:s3cr3tpass@proxy.local:2121".to_string(),
                    username: None,
                    password: None,
                }),
                providers: Vec::new(),
                inputs: Vec::new(),
                aliases: Vec::new(),
            }],
            ..Config::default()
        };
        let err = config
            .prepare(
                temp_dir.path().join("config.yml").to_string_lossy().as_ref(),
                temp_dir.path().to_string_lossy().as_ref(),
            )
            .expect_err("invalid named proxy url must be rejected");
        assert_eq!(err.message(), "Proxy 'vpn': Unsupported proxy scheme 'ftp' in URL: ftp://proxy.local:2121");
    }
}
