use crate::{
    model::{
        ApiProxyConfig, ApiProxyServerInfo, CompiledMappings, Config, ConfigInput, ConfigInputFlags,
        ConfigInputOptions, ConfigTarget, CustomStreamResponse, FailoverOverrides, GracePeriodOptions, HdHomeRunConfig,
        HdHomeRunFlags, MediaToolCapabilities, PluginsConfig, ProxyUserCredentials, ReverseProxyDisabledHeaderConfig,
        ScheduleConfig, SourcesConfig, TargetOutput, TargetOverridesEntry, VodCatalogueSources,
    },
    utils,
};
use arc_swap::{ArcSwap, ArcSwapOption};
use log::{error, warn};
use rand::RngExt;
use shared::{
    defaults::{
        CHANNEL_UNAVAILABLE, HLS_SESSION_OR_LEASE_EXPIRED, LOW_PRIORITY_PREEMPTED, MAINTENANCE, PANEL_API_PROVISIONING,
        PANEL_API_PROVISIONING_HLS_SEGMENT_COUNT, PANEL_API_PROVISIONING_HLS_SEGMENT_PREFIX,
        PROVIDER_CONNECTIONS_EXHAUSTED, USER_ACCOUNT_EXPIRED, USER_CONNECTIONS_EXHAUSTED,
    },
    error::TuliproxError,
    model::{ClusterFlags, ConfigPaths, GeoIpUnavailablePolicy},
};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};
use tuliprox_mpegts::transport_stream_buffer::TransportStreamBuffer;

/// Gates the 24/7 TV channel feature. Config validation, route
/// mounting and channel startup all check this one flag.
pub const TV_CHANNELS_ENABLED: bool = true;

fn generate_secret() -> [u8; 32] {
    let mut secret = [0u8; 32];
    // The thread RNG is a ChaCha CSPRNG seeded from the operating system; unlike `SysRng` it cannot fail, so the
    // config load never panics over entropy.
    rand::rng().fill(&mut secret);
    secret
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub config: Arc<ArcSwap<Config>>,
    pub sources: Arc<ArcSwap<SourcesConfig>>,
    pub hdhomerun: Arc<ArcSwapOption<HdHomeRunConfig>>,
    /// Mirror of `Config.plugins`, so plugin settings writes can swap the
    /// section without rebuilding `Config`.
    pub plugins: Arc<ArcSwapOption<PluginsConfig>>,
    pub api_proxy: Arc<ArcSwapOption<ApiProxyConfig>>,
    pub file_locks: Arc<utils::FileLockManager>,
    pub paths: Arc<ArcSwap<ConfigPaths>>,
    pub custom_stream_response: Arc<ArcSwapOption<CustomStreamResponse>>,
    pub access_token_secret: [u8; 32],
    pub encrypt_secret: [u8; 16],
    pub media_tools: Arc<MediaToolCapabilities>,
    pub failover: Arc<ArcSwap<FailoverOverrides>>,
}

impl AppConfig {
    /// Override section of `target` from the current failover snapshot.
    pub fn failover_section(&self, target: &str) -> Option<Arc<TargetOverridesEntry>> {
        self.failover.load().sections.get(target).map(Arc::clone)
    }

    #[must_use]
    pub fn resolve_storage_dir(&self) -> std::path::PathBuf {
        let paths = self.paths.load();
        let config = self.config.load();
        crate::utils::resolve_storage_dir(&paths.storage_path, &config.storage_dir)
    }

    pub fn set_config(&self, config: Config) -> Result<(), TuliproxError> {
        self.mirror_plugins(&config);
        self.config.store(Arc::new(config));
        self.prepare_paths();
        Ok(())
    }

    fn mirror_plugins(&self, config: &Config) {
        self.plugins.store(config.plugins.as_ref().map(|plugins| Arc::new(plugins.clone())));
    }

    pub fn set_sources(&self, sources: SourcesConfig) -> Result<(), TuliproxError> {
        // Validate the candidate before publishing it: a rejected save or
        // reload leaves the previous sources live and untouched.
        self.validate_sources(&sources)?;
        self.sources.store(Arc::new(sources));
        Ok(())
    }

    /// Check a candidate without publishing it or changing any runtime
    /// state. Writers call this before they persist anything, so a
    /// rejected candidate leaves files, the user DB and the live config
    /// untouched. The checks are the duplicate music passwords (with
    /// the repair rule below), duplicate music ids,
    /// and the target user references of the `STRM` and `HDHomeRun`
    /// outputs.
    pub fn validate_api_proxy_candidate(&self, candidate: &ApiProxyConfig) -> Result<(), TuliproxError> {
        self.check_no_new_duplicate_subsonic_passwords(candidate)?;
        Self::check_no_duplicate_music_keys(candidate)?;
        self.check_target_user_references(candidate)
    }

    /// Two accounts with the same music id would share one music
    /// state, so a candidate that carries one is a config error.
    /// Accounts without a music id have no key and cannot collide.
    fn check_no_duplicate_music_keys(candidate: &ApiProxyConfig) -> Result<(), TuliproxError> {
        let duplicates = crate::model::duplicate_music_state_keys(&candidate.user);
        // Name the second account of the first colliding key in
        // encounter order. HashMap iteration has no encounter
        // order, so walk the accounts and answer at the first key
        // that the duplicate map carries with this account second.
        for target_user in &candidate.user {
            for user in &target_user.credentials {
                if let Some(key) = user.music_state_key() {
                    if let Some(usernames) = duplicates.get(&key) {
                        if usernames.len() > 1 && usernames[1] == user.username {
                            return Err(TuliproxError::Config(format!(
                                "music_id values should be unique: duplicate value for user '{}'",
                                user.username
                            )));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn set_api_proxy(&self, api_proxy: ApiProxyConfig) -> Result<(), TuliproxError> {
        self.validate_api_proxy_candidate(&api_proxy)?;
        self.api_proxy.store(Some(Arc::new(api_proxy)));
        self.apply_target_user_effects();
        Ok(())
    }

    /// Startup publish only: an existing duplicate music password is
    /// logged and stored instead of failing the start. The apiKey lookup
    /// rejects a value that matches more than one user, so apiKey auth
    /// stays off for the duplicated value while token auth keeps working.
    /// Accounts that share one music id also publish,
    /// but the music state store blocks their music access until the
    /// collision is fixed. Saves use the strict `set_api_proxy` above.
    /// Target user references are still checked before anything goes live.
    pub fn set_api_proxy_at_startup(&self, api_proxy: ApiProxyConfig) -> Result<(), TuliproxError> {
        for username in Self::duplicate_subsonic_password_usernames(&api_proxy) {
            error!(
                "subsonic_password values should be unique: duplicate value for user '{username}'; \
                 apiKey auth is disabled for the duplicated value until it is fixed"
            );
        }
        for (key, usernames) in crate::model::duplicate_music_state_keys(&api_proxy.user) {
            error!(
                "music_id values should be unique: users {} share the music state key '{key}'; \
                 their music access stays disabled until it is fixed",
                usernames.join(", ")
            );
        }
        self.check_target_user_references(&api_proxy)?;
        self.api_proxy.store(Some(Arc::new(api_proxy)));
        self.apply_target_user_effects();
        Ok(())
    }

    fn duplicate_subsonic_password_usernames(api_proxy: &ApiProxyConfig) -> Vec<String> {
        let mut seen: HashSet<&str> = HashSet::new();
        let mut duplicates = Vec::new();
        for target_user in &api_proxy.user {
            for user in &target_user.credentials {
                let Some(password) = user.subsonic_password.as_deref().map(str::trim).filter(|value| !value.is_empty())
                else {
                    continue;
                };
                if !seen.insert(password) {
                    duplicates.push(user.username.clone());
                }
            }
        }
        duplicates
    }

    /// Password -> usernames for every duplicated music password.
    fn duplicate_subsonic_password_groups(api_proxy: &ApiProxyConfig) -> HashMap<String, Vec<String>> {
        let mut groups: HashMap<String, Vec<String>> = HashMap::new();
        for target_user in &api_proxy.user {
            for user in &target_user.credentials {
                let Some(password) = user.subsonic_password.as_deref().map(str::trim).filter(|value| !value.is_empty())
                else {
                    continue;
                };
                groups.entry(password.to_string()).or_default().push(user.username.clone());
            }
        }
        groups.retain(|_, usernames| usernames.len() > 1);
        groups
    }

    /// A duplicate group that the live config already carries stays
    /// editable, so an admin can fix the accounts around it or remove
    /// it: shrinking the group (moving or deleting a member) passes,
    /// only a username that newly joins a group fails. The apiKey
    /// lookup stays fail-closed for a value that remains duplicated.
    fn check_no_new_duplicate_subsonic_passwords(&self, candidate: &ApiProxyConfig) -> Result<(), TuliproxError> {
        let candidate_groups = Self::duplicate_subsonic_password_groups(candidate);
        if candidate_groups.is_empty() {
            return Ok(());
        }
        let live_groups = self
            .api_proxy
            .load()
            .as_ref()
            .map_or_else(HashMap::new, |live| Self::duplicate_subsonic_password_groups(live));
        for (password, usernames) in &candidate_groups {
            let offender = match live_groups.get(password) {
                Some(live_usernames) => {
                    let mut live_sorted = live_usernames.clone();
                    live_sorted.sort();
                    // Name the member that newly joins the live group.
                    // No such member means the edit only retains or
                    // shrinks the group, which stays allowed.
                    match usernames.iter().find(|name| live_sorted.binary_search(name).is_err()) {
                        Some(joiner) => joiner,
                        None => continue,
                    }
                }
                None => &usernames[1],
            };
            return Err(TuliproxError::Config(format!(
                "subsonic_password values should be unique: duplicate value for user '{offender}'"
            )));
        }
        Ok(())
    }

    pub fn set_mappings(&self, mapping_path: &str, mappings_cfg: &CompiledMappings) {
        self.set_mapping_path(Some(mapping_path));
        let sources = self.sources.load();

        // Warn only if mappings were actually loaded; target mapping stores still need updating below.
        if !mappings_cfg.mappings.is_empty() {
            // Collect all mapping_ids referenced by targets
            let mut referenced_ids: HashSet<&str> = HashSet::new();
            for source in &sources.sources {
                for target in &source.targets {
                    if let Some(ref ids) = target.mapping_ids {
                        for id in ids {
                            referenced_ids.insert(id.as_str());
                        }
                    }
                }
            }

            // Warn about loaded-but-unreferenced mappings (may be intentional template/experiment files)
            for mapping in &mappings_cfg.mappings {
                if !referenced_ids.contains(mapping.id.as_str()) {
                    warn!(
                        "Mapping '{}' is loaded but not referenced by any target; it has no effect unless added to a target mapping list",
                        mapping.id
                    );
                }
            }

            // Warn about mappings that have neither mapper nor counter
            for mapping in &mappings_cfg.mappings {
                let has_mapper = !mapping.rules.is_empty();
                let has_counter = !mapping.counters.is_empty();
                if !has_mapper && !has_counter {
                    warn!("Mapping '{}' has neither mapper nor counter and has no effect", mapping.id);
                }
            }
        }

        sources.attach_mappings(mappings_cfg);
    }

    fn check_candidate_username(
        candidate: &ApiProxyConfig,
        output_username: Option<&str>,
        target_name: &str,
    ) -> Result<(), TuliproxError> {
        let Some(username) = output_username else { return Ok(()) };
        let Some(credentials) = candidate.get_user_credentials(username) else {
            return Err(TuliproxError::Config(format!("User: {username} does not exist")));
        };
        match candidate.get_target_name(&credentials.username, &credentials.password) {
            Some((_, candidate_target)) if candidate_target == target_name => Ok(()),
            Some(_) => Err(TuliproxError::Config(format!("User:{username} does not belong to target: {target_name}"))),
            None => Err(TuliproxError::Config(format!("User: {username} does not exist"))),
        }
    }

    /// Pure reference check against the candidate. Nothing is stored,
    /// so a failure leaves every runtime snapshot untouched.
    fn check_target_user_references(&self, candidate: &ApiProxyConfig) -> Result<(), TuliproxError> {
        let check_homerun = {
            let config = self.config.load();
            config.hdhomerun.as_ref().is_some_and(|h| h.flags.contains(HdHomeRunFlags::Enabled))
        };
        let sources = self.sources.load();
        for source in &sources.sources {
            for target in &source.targets {
                for output in &target.output {
                    match output {
                        TargetOutput::Xtream(_)
                        | TargetOutput::M3u(_)
                        | TargetOutput::Plugin(_)
                        | TargetOutput::Subsonic(_)
                        | TargetOutput::Stremio(_) => {}
                        TargetOutput::Strm(strm_output) => {
                            Self::check_candidate_username(candidate, strm_output.username.as_deref(), &target.name)?;
                        }
                        TargetOutput::HdHomeRun(hdhomerun_output) => {
                            if check_homerun {
                                Self::check_candidate_username(
                                    candidate,
                                    Some(&hdhomerun_output.username),
                                    &target.name,
                                )?;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Mirror the `HDHomeRun` devices after a publish. Runs only once
    /// the candidate is live and cannot fail on the user references,
    /// which the validation phase already checked.
    fn apply_target_user_effects(&self) {
        let check_homerun = {
            let config = self.config.load();
            self.hdhomerun.store(config.hdhomerun.as_ref().map(|h| Arc::new(h.clone())));
            config.hdhomerun.as_ref().is_some_and(|h| h.flags.contains(HdHomeRunFlags::Enabled))
        };
        if check_homerun {
            let sources = self.sources.load();
            for source in &sources.sources {
                for target in &source.targets {
                    for output in &target.output {
                        if let TargetOutput::HdHomeRun(hdhomerun_output) = output {
                            let hdhr_name = &hdhomerun_output.device;
                            if let Some(old_hdhomerun) = self.hdhomerun.load().clone() {
                                let mut hdhomerun = (*old_hdhomerun).clone();
                                for device in &mut hdhomerun.devices {
                                    if &device.name == hdhr_name {
                                        device.t_username.clone_from(&hdhomerun_output.username);
                                        device.t_enabled = true;
                                    }
                                }
                                self.hdhomerun.store(Some(Arc::new(hdhomerun)));
                            }
                        }
                    }
                }
            }
        }

        let guard = self.hdhomerun.load();
        if let Some(hdhomerun) = &*guard {
            for device in &hdhomerun.devices {
                if !device.t_enabled {
                    warn!("HdHomeRun device '{}' has no username and will be disabled", device.name);
                }
            }
        }
    }

    pub fn is_reverse_proxy_resource_rewrite_enabled(&self) -> bool {
        let config = self.config.load();
        config.reverse_proxy.as_ref().is_none_or(|r| !r.resource_rewrite_disabled)
    }

    /// The secret used to rewrite resource URLs, falling back to the configured
    /// encrypt secret. Derived entirely from this configuration, so callers do
    /// not need the server state to obtain it.
    pub fn get_encrypt_secret(&self) -> [u8; 16] {
        self.get_reverse_proxy_rewrite_secret().unwrap_or(self.encrypt_secret)
    }

    pub fn get_reverse_proxy_rewrite_secret(&self) -> Option<[u8; 16]> {
        let config = self.config.load();
        config.reverse_proxy.as_ref().and_then(|r| r.rewrite_secret)
    }

    fn intern_get_target_for_user(
        &self,
        user_target: Option<(Arc<ProxyUserCredentials>, String)>,
    ) -> Option<(Arc<ProxyUserCredentials>, Arc<ConfigTarget>)> {
        match user_target {
            Some((user, target_name)) => {
                let sources = self.sources.load();
                for source in &sources.sources {
                    for target in &source.targets {
                        if target_name.eq_ignore_ascii_case(&target.name) {
                            return Some((Arc::clone(&user), Arc::clone(target)));
                        }
                    }
                }
                None
            }
            None => None,
        }
    }

    /// Whether the named target's music is visible through the music
    /// APIs: the target carries a `subsonic` output and at least one of
    /// its source inputs is a music input. The single predicate behind
    /// the music view, the radio lists and `capabilities.music`.
    pub fn target_has_music(&self, target_name: &str) -> bool { self.sources.load().target_has_music(target_name) }

    pub fn get_inputs_for_target(&self, target_name: &str) -> Option<Vec<Arc<ConfigInput>>> {
        let sources = self.sources.load();
        if let Some(inputs) = sources.get_source_inputs_by_target_by_name(target_name) {
            let result: Vec<Arc<ConfigInput>> =
                sources.inputs.iter().filter(|s| inputs.contains(&s.name)).map(Arc::clone).collect();
            if !result.is_empty() {
                return Some(result);
            }
        }
        None
    }

    /// The first expiry among the target's enabled inputs, each counted with its longest valid account.
    pub fn target_inputs_exp_date(&self, target_name: &str) -> Option<i64> {
        self.get_inputs_for_target(target_name)?.iter().filter_map(|input| input.latest_valid_exp_date()).min()
    }

    /// A cluster explicitly skipped by every target input is not served, even if its last
    /// database is still on disk. With no input configuration there is no explicit skip.
    pub fn skipped_playlist_clusters(&self, target_name: &str) -> ClusterFlags {
        let Some(inputs) = self.get_inputs_for_target(target_name) else { return ClusterFlags::empty() };
        let mut skipped = ClusterFlags::empty();
        for (cluster, flag) in [
            (ClusterFlags::Live, ConfigInputFlags::SkipLive),
            (ClusterFlags::Vod, ConfigInputFlags::SkipVod),
            (ClusterFlags::Series, ConfigInputFlags::SkipSeries),
        ] {
            if inputs.iter().all(|input| input.has_flag(flag)) {
                skipped.insert(cluster);
            }
        }
        skipped
    }

    pub fn vod_catalogue_sources(&self, target_name: &str) -> VodCatalogueSources {
        VodCatalogueSources::from_target_inputs(self.get_inputs_for_target(target_name).as_deref().unwrap_or_default())
    }

    pub fn get_target_for_username(&self, username: &str) -> Option<(Arc<ProxyUserCredentials>, Arc<ConfigTarget>)> {
        if let Some(credentials) = self.get_user_credentials(username) {
            return self.api_proxy.load().as_ref().and_then(|api_proxy| {
                self.intern_get_target_for_user(api_proxy.get_target_name(&credentials.username, &credentials.password))
            });
        }
        None
    }

    pub fn get_target_for_user(
        &self,
        username: &str,
        password: &str,
    ) -> Option<(Arc<ProxyUserCredentials>, Arc<ConfigTarget>)> {
        self.api_proxy
            .load()
            .as_ref()
            .and_then(|api_proxy| self.intern_get_target_for_user(api_proxy.get_target_name(username, password)))
    }

    pub fn get_target_for_user_by_token(&self, token: &str) -> Option<(Arc<ProxyUserCredentials>, Arc<ConfigTarget>)> {
        self.api_proxy
            .load()
            .as_ref()
            .and_then(|api_proxy| self.intern_get_target_for_user(api_proxy.get_target_name_by_token(token)))
    }

    pub fn get_user_credentials(&self, username: &str) -> Option<Arc<ProxyUserCredentials>> {
        self.api_proxy.load().as_ref().as_ref().and_then(|api_proxy| api_proxy.get_user_credentials(username))
    }

    /// Whether `owner` may own new private recordings and enabled private rules.
    ///
    /// Web users are governed by their role permissions alone. An API user additionally needs the
    /// `private_recordings` player feature, read from the live configuration; an API user who is no
    /// longer configured is denied.
    pub fn private_recordings_allowed(&self, owner: &shared::model::UserId) -> bool {
        let Some(username) = owner.api_username() else {
            return true;
        };
        self.get_user_credentials(&username).is_some_and(|user| user.player_features.private_recordings)
    }

    pub fn live_api_user_recording_quotas(&self) -> HashMap<shared::model::UserId, u64> {
        let mut map = HashMap::new();
        if let Some(api_proxy) = self.api_proxy.load().as_ref() {
            for target_user in &api_proxy.user {
                for user in &target_user.credentials {
                    if let Some(quota) = user.player_features.recording_quota_bytes {
                        map.insert(shared::model::UserId::api(&user.username), quota);
                    }
                }
            }
        }
        map
    }

    pub fn live_api_user_max_concurrent_recordings_for(&self, owner: &shared::model::UserId) -> Option<u32> {
        let username = owner.api_username()?;
        self.get_user_credentials(&username).and_then(|user| user.player_features.max_concurrent_recordings)
    }

    pub fn get_auth_error_status(&self) -> axum::http::StatusCode {
        let status = self
            .api_proxy
            .load()
            .as_ref()
            .map_or(shared::defaults::default_auth_error_status(), |api_proxy| api_proxy.auth_error_status);
        axum::http::StatusCode::from_u16(status).unwrap_or(axum::http::StatusCode::FORBIDDEN)
    }

    pub fn get_input_by_name(&self, input_name: &Arc<str>) -> Option<Arc<ConfigInput>> {
        let sources = self.sources.load();
        for input in &sources.inputs {
            if &input.name == input_name {
                return Some(Arc::clone(input));
            }
        }
        None
    }

    /// Resolves a member name — an input name or one of its alias names — to the owning input.
    pub fn get_input_by_member_name(&self, member_name: &Arc<str>) -> Option<Arc<ConfigInput>> {
        self.sources.load().get_input_by_member_name(member_name).cloned()
    }

    pub fn get_input_options_by_name(&self, input_name: &Arc<str>) -> Option<ConfigInputOptions> {
        let sources = self.sources.load();
        for input in &sources.inputs {
            if &input.name == input_name {
                return input.options.clone();
            }
        }
        None
    }

    /// Names of inputs and their aliases that sign redirects. An item carries the name of the
    /// account that fetched it, and an alias inherits the signing of its input, so both names
    /// are keys of the set.
    pub fn signed_input_names(&self) -> Arc<HashSet<Arc<str>>> {
        let sources = self.sources.load();
        let mut names: HashSet<Arc<str>> = HashSet::new();
        for input in &sources.inputs {
            if input.redirect_signing().is_some() {
                names.insert(Arc::clone(&input.name));
                for alias in input.aliases.iter().flatten() {
                    names.insert(Arc::clone(&alias.name));
                }
            }
        }
        Arc::new(names)
    }

    pub fn get_input_by_id(&self, input_id: u16) -> Option<Arc<ConfigInput>> {
        let sources = self.sources.load();
        for input in &sources.inputs {
            if input.id == input_id {
                return Some(Arc::clone(input));
            }
            if let Some(aliases) = input.aliases.as_ref() {
                for alias in aliases {
                    if alias.id == input_id {
                        return Some(Arc::new(input.as_input(alias)));
                    }
                }
            }
        }
        None
    }

    pub fn get_target_by_id(&self, target_id: u16) -> Option<Arc<ConfigTarget>> {
        let sources = self.sources.load();
        sources.get_target_by_id(target_id)
    }

    fn check_unique_input_names(inputs: &[Arc<ConfigInput>]) -> Result<(), TuliproxError> {
        let mut seen_names: HashSet<String> = HashSet::new();
        for input in inputs {
            let input_name = input.name.trim();
            if input_name.is_empty() {
                return Err(TuliproxError::Config("input name required".to_string()));
            }
            if seen_names.contains(input_name) {
                return Err(TuliproxError::Config(format!("input names should be unique: {input_name}")));
            }
            seen_names.insert(input_name.to_string());
            if let Some(aliases) = &input.aliases {
                for alias in aliases {
                    let input_name = alias.name.trim().to_string();
                    if input_name.is_empty() {
                        return Err(TuliproxError::Config("input name required".to_string()));
                    }
                    if seen_names.contains(&input_name) {
                        return Err(TuliproxError::Config(format!(
                            "input and alias names should be unique: {input_name}"
                        )));
                    }
                    seen_names.insert(input_name.clone());
                }
            }
        }

        Ok(())
    }

    /// A schedule may name a source that no input uses any more. Only that schedule has nothing to do then, so this
    /// is a warning and not a reason to refuse the configuration.
    fn warn_unused_scheduled_epg_sources(&self, sources: &SourcesConfig) {
        let config = self.config.load();
        let schedules: &[ScheduleConfig] = config.schedules.as_deref().unwrap_or(&[]);
        for name in Self::unused_scheduled_epg_source_names(schedules, sources) {
            warn!("No input uses the EPG source '{name}' that a schedule names");
        }
    }

    /// The names the schedules carry that no input of `sources` uses, in schedule order.
    fn unused_scheduled_epg_source_names(schedules: &[ScheduleConfig], sources: &SourcesConfig) -> Vec<String> {
        let is_used = |name: &str| {
            sources
                .inputs
                .iter()
                .filter_map(|input| input.epg.as_ref())
                .flat_map(|epg| &epg.sources)
                .any(|source| source.name.as_deref() == Some(name))
        };
        schedules
            .iter()
            .filter_map(|schedule| schedule.epg_sources.as_ref())
            .flatten()
            .filter(|name| !is_used(name))
            .cloned()
            .collect()
    }

    fn check_scheduled_targets(&self, target_names: &HashSet<Cow<str>>) -> Result<(), TuliproxError> {
        let config = self.config.load();
        if let Some(schedules) = &config.schedules {
            for schedule in schedules {
                if let Some(targets) = &schedule.targets {
                    for target_name in targets {
                        if !target_names.contains(target_name.as_str()) {
                            return Err(TuliproxError::Config(format!(
                                "Unknown target name in scheduler: {target_name}"
                            )));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /**
     *  if `include_computed` set to true for `app_state`
     */
    pub fn prepare(&mut self, include_computed: bool) -> Result<(), TuliproxError> {
        // The initial `Config` is built before `AppConfig`, so `set_config` never sees it.
        self.mirror_plugins(&self.config.load());
        if include_computed {
            self.access_token_secret = generate_secret();
            self.encrypt_secret = <&[u8] as TryInto<[u8; 16]>>::try_into(&generate_secret()[0..16])
                .map_err(|err| TuliproxError::Crypto(err.to_string()))?;
            self.prepare_paths();
        } else {
            self.prepare_mapping_path();
            self.prepare_template_path();
            self.prepare_custom_stream_response();
        }

        self.prepare_sources()?;

        Ok(())
    }

    fn prepare_sources(&self) -> Result<(), TuliproxError> {
        let sources = self.sources.load();
        self.validate_sources(&sources)
    }

    /// Two distinct target names must not normalize to the same
    /// storage directory: they would share every stored file.
    fn check_target_storage_collisions(sources: &SourcesConfig) -> Result<(), TuliproxError> {
        let mut seen: HashMap<String, &str> = HashMap::new();
        for source in &sources.sources {
            for target in &source.targets {
                let normalized = crate::utils::normalize_target_storage_name(&target.name);
                match seen.get(&normalized) {
                    Some(existing) if *existing != target.name.as_str() => {
                        return Err(TuliproxError::Config(format!(
                            "Target names '{existing}' and '{}' map to the same storage directory '{normalized}'",
                            target.name
                        )));
                    }
                    Some(_) => {}
                    None => {
                        seen.insert(normalized, target.name.as_str());
                    }
                }
            }
        }
        Ok(())
    }

    /// Checks one candidate against the live config (schedules and library
    /// scan directories) without publishing it.
    fn validate_sources(&self, sources: &SourcesConfig) -> Result<(), TuliproxError> {
        if !TV_CHANNELS_ENABLED {
            if let Some(input) = sources.inputs.iter().find(|input| input.input_type.is_tv_channel()) {
                return Err(TuliproxError::ConfigInput(format!(
                    "tv_channel inputs are not available in this release (input: {})",
                    input.name
                )));
            }
        }
        let target_names = sources.get_unique_target_names();
        self.check_scheduled_targets(&target_names)?;
        self.warn_unused_scheduled_epg_sources(sources);
        Self::check_unique_input_names(&sources.inputs)?;
        Self::check_target_storage_collisions(sources)?;
        let config = self.config.load();
        let scan_directories: &[crate::model::LibraryScanDirectory] =
            config.library.as_ref().map_or(&[], |library| library.scan_directories.as_slice());
        crate::model::validate_input_directories(&sources.inputs, scan_directories)?;
        Ok(())
    }

    fn set_mapping_path(&self, mapping_path: Option<&str>) {
        self.set_optional_path(
            mapping_path,
            utils::resolve_mapping_file_path,
            |paths| &paths.mapping_file_path,
            |paths, value| paths.mapping_file_path = value,
        );
    }

    fn set_template_path(&self, template_path: Option<&str>) {
        self.set_optional_path(
            template_path,
            utils::resolve_template_file_path,
            |paths| &paths.template_file_path,
            |paths, value| paths.template_file_path = value,
        );
    }

    /// Shared body of `set_mapping_path` / `set_template_path`.
    /// Resolves a candidate file path, compares it with the current value
    /// (read via `getter`), and only stores a new `ConfigPaths` when the
    /// value actually changed.
    fn set_optional_path<R, G, S>(&self, requested: Option<&str>, resolver: R, getter: G, setter: S)
    where
        R: Fn(&str, Option<&str>) -> String,
        G: Fn(&ConfigPaths) -> &Option<String>,
        S: Fn(&mut ConfigPaths, Option<String>),
    {
        let paths_guard = self.paths.load();
        let new_path = Some(resolver(paths_guard.config_path.as_str(), requested));
        if getter(&paths_guard).as_deref() != new_path.as_deref() {
            let mut new_paths = (**paths_guard).clone();
            setter(&mut new_paths, new_path);
            self.paths.store(Arc::new(new_paths));
        }
    }

    fn prepare_mapping_path(&self) {
        let config = self.config.load();
        self.set_mapping_path(config.mapping_path.as_deref());
    }

    fn prepare_template_path(&self) {
        let config = self.config.load();
        self.set_template_path(config.template_path.as_deref());
    }

    fn prepare_paths(&self) {
        self.prepare_mapping_path();
        self.prepare_template_path();
        self.prepare_custom_stream_response();
    }

    fn prepare_custom_stream_response(&self) {
        let config = self.config.load();
        if let Some(custom_stream_response_path) = config.custom_stream_response_path.as_ref() {
            fn load_and_set_file(file_path: &Path) -> Option<TransportStreamBuffer> {
                if file_path.exists() {
                    // Enforce maximum file size (10 MB)
                    if let Ok(meta) = std::fs::metadata(file_path) {
                        const MAX_RESPONSE_SIZE: u64 = 10 * 1024 * 1024;
                        if meta.len() > MAX_RESPONSE_SIZE {
                            error!(
                                "Custom stream response file too large ({} bytes): {}",
                                meta.len(),
                                file_path.display()
                            );
                            return None;
                        }
                    }
                    // Quick MPEG-TS sync-byte check (0x47)
                    if let Ok(mut f) = File::open(file_path) {
                        let mut buf = [0u8; 1];
                        if f.read_exact(&mut buf).is_err() || buf[0] != 0x47 {
                            error!("Invalid MPEG-TS file: {}", file_path.display());
                            return None;
                        }
                    }

                    match utils::read_file_as_bytes(&PathBuf::from(&file_path)) {
                        Ok(data) => Some(TransportStreamBuffer::new(data)),
                        Err(err) => {
                            error!("Failed to load a resource file: {} {err}", file_path.display());
                            None
                        }
                    }
                } else {
                    None
                }
            }

            let path = PathBuf::from(custom_stream_response_path);
            let home_path = self.paths.load().home_path.clone();
            let path = utils::make_path_absolute(&path, home_path.as_str());

            let paths = self.paths.load_full();
            let mut new_paths = paths.as_ref().clone();
            new_paths.custom_stream_response_path = Some(path.to_string_lossy().to_string());
            self.paths.store(Arc::new(new_paths));

            let channel_unavailable = load_and_set_file(&path.join(CHANNEL_UNAVAILABLE));
            let user_connections_exhausted = load_and_set_file(&path.join(USER_CONNECTIONS_EXHAUSTED));
            let provider_connections_exhausted = load_and_set_file(&path.join(PROVIDER_CONNECTIONS_EXHAUSTED));
            let low_priority_preempted = load_and_set_file(&path.join(LOW_PRIORITY_PREEMPTED))
                .or_else(|| provider_connections_exhausted.clone());
            let user_account_expired = load_and_set_file(&path.join(USER_ACCOUNT_EXPIRED));
            let panel_api_provisioning = load_and_set_file(&path.join(PANEL_API_PROVISIONING));
            let hls_session_or_lease_expired = load_and_set_file(&path.join(HLS_SESSION_OR_LEASE_EXPIRED));
            let maintenance = load_and_set_file(&path.join(MAINTENANCE));
            let panel_api_provisioning_hls_segments = (0..PANEL_API_PROVISIONING_HLS_SEGMENT_COUNT)
                .filter_map(|index| {
                    let filename = format!("{PANEL_API_PROVISIONING_HLS_SEGMENT_PREFIX}{index:03}.ts");
                    load_and_set_file(&path.join(filename))
                })
                .collect();
            self.custom_stream_response.store(Some(Arc::new(CustomStreamResponse {
                channel_unavailable,
                user_connections_exhausted,
                provider_connections_exhausted,
                low_priority_preempted,
                user_account_expired,
                panel_api_provisioning,
                hls_session_or_lease_expired,
                maintenance,
                panel_api_provisioning_hls_segments,
            })));
        }
    }

    pub fn get_server_info(&self, server_info_name: &str) -> Option<ApiProxyServerInfo> {
        let guard = self.api_proxy.load();
        if let Some(api_proxy) = guard.as_ref() {
            let server_info_list = &api_proxy.server;
            server_info_list.iter().find(|c| c.name.eq(server_info_name)).cloned()
        } else {
            None
        }
    }

    pub fn get_user_server_info(&self, user: &ProxyUserCredentials) -> Option<ApiProxyServerInfo> {
        if user.is_recording_proxy_user() {
            return Some(self.config.load().api.local_server_info());
        }
        let server_info_name = user.server.as_ref().map_or("default", |server_name| server_name.as_str());
        self.get_server_info(server_info_name)
    }

    pub fn get_disabled_headers(&self) -> Option<ReverseProxyDisabledHeaderConfig> {
        let config = self.config.load();
        config.get_disabled_headers()
    }

    pub fn get_grace_options(&self) -> GracePeriodOptions { self.config.load().get_grace_options() }

    pub fn get_geoip_unavailable_policy(&self) -> GeoIpUnavailablePolicy {
        self.config.load().get_geoip_unavailable_policy()
    }

    pub async fn is_ffprobe_enabled(&self) -> bool {
        let ffprobe_enabled_in_config = {
            let config = self.config.load();
            config.metadata_update.as_ref().is_some_and(|metadata| metadata.ffprobe.enabled)
        };
        if !ffprobe_enabled_in_config {
            return false;
        }

        self.media_tools.is_ffprobe_available().await
    }

    pub async fn is_ffmpeg_available(&self) -> bool { self.media_tools.is_ffmpeg_available().await }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{CompiledMapping, CompiledMappingRule, ConfigSource, MappingProgram},
        utils::FileLockManager,
    };
    use shared::{
        foundation::{Filter, MapperScript},
        model::{ConfigPaths, ProcessingOrder},
        utils::Internable,
    };

    fn empty_paths() -> ConfigPaths {
        ConfigPaths {
            home_path: String::new(),
            config_path: String::new(),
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
        }
    }

    fn test_app_config_with_target(target: Arc<ConfigTarget>) -> AppConfig {
        AppConfig {
            config: Arc::new(ArcSwap::from_pointee(Config::default())),
            sources: Arc::new(ArcSwap::from_pointee(SourcesConfig {
                sources: vec![ConfigSource { inputs: Vec::new(), targets: vec![target] }],
                ..SourcesConfig::default()
            })),
            hdhomerun: Arc::new(ArcSwapOption::default()),
            plugins: Arc::default(),
            api_proxy: Arc::new(ArcSwapOption::default()),
            file_locks: Arc::new(FileLockManager::default()),
            paths: Arc::new(ArcSwap::from_pointee(empty_paths())),
            custom_stream_response: Arc::new(ArcSwapOption::default()),
            access_token_secret: [0; 32],
            encrypt_secret: [0; 16],
            media_tools: Arc::new(MediaToolCapabilities::new()),
            failover: Arc::default(),
        }
    }

    #[test]
    fn member_name_resolution_finds_the_owning_input_for_an_alias() {
        let alias = crate::model::ConfigInputAlias {
            id: 2,
            name: "portal-alias".intern(),
            url: "http://portal-alias.example/".to_string(),
            username: None,
            password: None,
            priority: 0,
            max_connections: 1,
            exp_date: None,
            enabled: true,
            stalker: None,
            account_disabled_reason: None,
        };
        let input = ConfigInput {
            id: 1,
            name: "portal".intern(),
            url: "http://portal.example/".to_string(),
            enabled: true,
            aliases: Some(vec![alias]),
            ..ConfigInput::default()
        };
        let group_lookup = shared::model::provider_saturation::build_group_lookup(std::slice::from_ref(&input));
        let mut app_config = test_app_config_with_target(target_with_mapping_id("map1"));
        app_config.sources = Arc::new(ArcSwap::from_pointee(SourcesConfig {
            inputs: vec![Arc::new(input)],
            group_lookup,
            ..SourcesConfig::default()
        }));

        // An item fetched by an alias names the alias; only the owning input holds the configuration.
        assert_eq!(
            app_config.get_input_by_member_name(&"portal-alias".intern()).map(|input| input.name.to_string()),
            Some("portal".to_string())
        );
        assert_eq!(
            app_config.get_input_by_member_name(&"portal".intern()).map(|input| input.name.to_string()),
            Some("portal".to_string())
        );
        assert!(app_config.get_input_by_member_name(&"unknown".intern()).is_none());
    }

    #[test]
    fn unused_scheduled_epg_sources_are_checked_against_the_candidate() {
        use shared::model::ScheduleTaskType;
        let schedule = |epg_sources: Option<Vec<String>>| ScheduleConfig {
            schedule: "0 0 5 * * * *".to_string(),
            task_type: ScheduleTaskType::EpgUpdate,
            targets: None,
            epg_sources,
            plugin: None,
            task: None,
            replace_target_contents: false,
        };
        let schedules = vec![schedule(Some(vec!["sport".to_string(), "news".to_string()])), schedule(None)];
        let named_source = |name: &str| crate::model::EpgSource {
            name: Some(name.intern()),
            account_input: None,
            source_type: crate::model::EpgSourceType::Xmltv,
            url: "https://example.invalid/guide.xml".to_string(),
            priority: 0,
            logo_override: false,
            channel_id: None,
            channel_title: None,
            match_names: Vec::new(),
            ics: None,
            cache_duration_seconds: None,
            generated: None,
        };
        let candidate_sources = |names: &[&str]| SourcesConfig {
            inputs: vec![Arc::new(ConfigInput {
                epg: Some(crate::model::EpgConfig {
                    sources: names.iter().map(|name| named_source(name)).collect(),
                    configured_sources: None,
                    smart_match: None,
                }),
                ..ConfigInput::default()
            })],
            ..SourcesConfig::default()
        };

        // The candidate dropped the last link to sport: the warning names it.
        assert_eq!(
            AppConfig::unused_scheduled_epg_source_names(&schedules, &candidate_sources(&["news"])),
            vec!["sport".to_string()]
        );
        assert_eq!(
            AppConfig::unused_scheduled_epg_source_names(&schedules, &candidate_sources(&["sport", "news"])),
            Vec::<String>::new()
        );
        assert_eq!(
            AppConfig::unused_scheduled_epg_source_names(&schedules, &SourcesConfig::default()),
            vec!["sport".to_string(), "news".to_string()]
        );
    }

    #[test]
    fn set_sources_rejects_an_invalid_candidate_and_keeps_the_previous_sources_live() {
        use shared::model::{InputType, LibraryConfigDto};

        let mut library =
            crate::model::LibraryConfig::from(&LibraryConfigDto { enabled: true, ..LibraryConfigDto::default() });
        library.scan_directories = vec![crate::model::LibraryScanDirectory {
            enabled: true,
            path: "/music".to_string(),
            name: "music".to_string(),
            ..Default::default()
        }];
        let app_config = test_app_config_with_target(target_with_mapping_id("map1"));
        app_config.config.store(Arc::new(Config { library: Some(library), ..Config::default() }));

        let music_input = |directory: &str| {
            Arc::new(ConfigInput {
                id: 1,
                name: "music".intern(),
                input_type: InputType::MusicLibrary,
                directories: vec![directory.intern()],
                radio: None,
                ..ConfigInput::default()
            })
        };
        let previous = Arc::new(SourcesConfig { inputs: vec![music_input("music")], ..SourcesConfig::default() });
        app_config.sources.store(Arc::clone(&previous));

        let candidate = SourcesConfig { inputs: vec![music_input("nope")], ..SourcesConfig::default() };
        let err = app_config.set_sources(candidate).expect_err("unknown directory must fail");
        assert!(err.to_string().contains("unknown library directory 'nope'"), "{err}");
        assert!(Arc::ptr_eq(&app_config.sources.load_full(), &previous));

        let valid = SourcesConfig { inputs: vec![music_input("music")], ..SourcesConfig::default() };
        app_config.set_sources(valid).expect("known directory passes");
        assert!(!Arc::ptr_eq(&app_config.sources.load_full(), &previous));
        assert_eq!(app_config.sources.load().inputs[0].name.as_ref(), "music");
    }

    #[test]
    fn set_sources_accepts_tv_channel_inputs() {
        use shared::model::InputType;

        const { assert!(TV_CHANNELS_ENABLED) }
        let app_config = test_app_config_with_target(target_with_mapping_id("map1"));
        let previous = app_config.sources.load_full();

        let tv_input = Arc::new(ConfigInput {
            id: 1,
            name: "tv".intern(),
            input_type: InputType::TvChannel,
            channels: Some(crate::model::TvInputConfig {
                channels: vec![crate::model::TvChannel {
                    name: "Prime".intern(),
                    schedule: vec![crate::model::TvScheduleItem::default()],
                    ..crate::model::TvChannel::default()
                }],
            }),
            ..ConfigInput::default()
        });
        let candidate = SourcesConfig { inputs: vec![tv_input], ..SourcesConfig::default() };
        app_config.set_sources(candidate).expect("tv_channel input passes while tv channels are enabled");
        assert!(!Arc::ptr_eq(&app_config.sources.load_full(), &previous), "accepted candidate is published");
        assert_eq!(app_config.sources.load().inputs[0].name.as_ref(), "tv");
    }

    #[test]
    fn prepare_accepts_tv_channel_inputs() {
        use shared::model::InputType;

        const { assert!(TV_CHANNELS_ENABLED) }
        let mut app_config = test_app_config_with_target(target_with_mapping_id("map1"));
        let tv_input = Arc::new(ConfigInput {
            id: 1,
            name: "tv".intern(),
            input_type: InputType::TvChannel,
            channels: Some(crate::model::TvInputConfig {
                channels: vec![crate::model::TvChannel {
                    name: "Prime".intern(),
                    schedule: vec![crate::model::TvScheduleItem::default()],
                    ..crate::model::TvChannel::default()
                }],
            }),
            ..ConfigInput::default()
        });
        // Store the candidate directly, bypassing set_sources: the
        // initial load path (used by the one-shot CLI) reaches
        // validate_sources through prepare instead.
        app_config.sources.store(Arc::new(SourcesConfig { inputs: vec![tv_input], ..SourcesConfig::default() }));
        app_config.prepare(false).expect("prepare passes while tv channels are enabled");
    }

    #[test]
    fn set_sources_rejects_target_names_that_collide_in_storage() {
        let named = |name: &str, id: u16| {
            let mut target = (*target_with_mapping_id("map1")).clone();
            target.name = name.to_string();
            target.id = id;
            Arc::new(target)
        };
        let app_config = test_app_config_with_target(named("first target", 1));
        let previous = app_config.sources.load_full();
        let candidate = SourcesConfig {
            sources: vec![ConfigSource { inputs: Vec::new(), targets: vec![named("a b", 1), named("a_b", 2)] }],
            ..SourcesConfig::default()
        };
        let err = app_config.set_sources(candidate).expect_err("colliding storage names must fail");
        assert!(err.to_string().contains("'a b'"), "{err}");
        assert!(err.to_string().contains("'a_b'"), "{err}");
        assert!(Arc::ptr_eq(&app_config.sources.load_full(), &previous), "rejected candidate stays unpublished");

        let distinct = SourcesConfig {
            sources: vec![ConfigSource { inputs: Vec::new(), targets: vec![named("a b", 1), named("a c", 2)] }],
            ..SourcesConfig::default()
        };
        app_config.set_sources(distinct).expect("distinct storage names pass");
    }

    fn target_with_mapping_id(mapping_id: &str) -> Arc<ConfigTarget> {
        Arc::new(ConfigTarget {
            curation: None,
            id: 1,
            enabled: true,
            name: "target".to_string(),
            options: None,
            sort: None,
            filter: crate::model::StagedFilter::default(),
            output: Vec::new(),
            rename: None,
            mapping_ids: Some(vec![mapping_id.to_string()]),
            mapping: Arc::new(ArcSwapOption::default()),
            favourites: None,
            processing_order: ProcessingOrder::Frm,
            execution_plan: crate::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
            managed_channels: Vec::new(),
        })
    }

    fn mappings_with_one_mapper(mapping_id: &str) -> CompiledMappings {
        CompiledMappings::new(vec![CompiledMapping {
            id: mapping_id.to_string(),
            rules: vec![CompiledMappingRule {
                name: None,
                filter: Filter::default(),
                program: MappingProgram::Dsl(MapperScript::parse("", None).expect("empty script should parse")),
            }],
            ..CompiledMapping::default()
        }])
    }

    fn empty_mappings() -> CompiledMappings { CompiledMappings::default() }

    fn config_with_plugins(enabled: bool) -> Config {
        let dto = shared::model::PluginsConfigDto { enabled, ..shared::model::PluginsConfigDto::default() };
        Config { plugins: Some(crate::model::PluginsConfig::from(&dto)), ..Config::default() }
    }

    #[test]
    fn set_config_mirrors_the_plugins_section_and_clears_it_again() {
        let app_config = test_app_config_with_target(target_with_mapping_id("map1"));
        assert!(app_config.plugins.load().is_none());

        app_config.set_config(config_with_plugins(true)).unwrap();
        assert!(app_config.plugins.load().as_ref().is_some_and(|plugins| plugins.enabled));
        assert!(app_config.config.load().plugins.as_ref().is_some_and(|plugins| plugins.enabled));

        app_config.set_config(Config::default()).unwrap();
        assert!(app_config.plugins.load().is_none(), "removing the section must clear the mirror");
    }

    #[test]
    fn prepare_mirrors_the_plugins_of_the_initial_config() {
        let mut app_config = test_app_config_with_target(target_with_mapping_id("map1"));
        app_config.config.store(Arc::new(config_with_plugins(true)));
        app_config.prepare(false).unwrap();
        assert!(app_config.plugins.load().as_ref().is_some_and(|plugins| plugins.enabled));
    }

    #[test]
    fn set_mappings_clears_existing_target_mappings_when_reload_is_empty() {
        let target = target_with_mapping_id("map1");
        let app_config = test_app_config_with_target(Arc::clone(&target));

        app_config.set_mappings("mappings", &mappings_with_one_mapper("map1"));
        assert!(target.mapping.load().is_some(), "initial mapping registration should attach mapping to target");

        app_config.set_mappings("mappings", &empty_mappings());
        assert!(target.mapping.load().is_none(), "empty mapping reload must clear stale target mappings");
    }

    #[test]
    fn set_mappings_does_not_attach_an_unrelated_mapping_for_unknown_id() {
        let target = target_with_mapping_id("missing");
        let app_config = test_app_config_with_target(Arc::clone(&target));

        app_config.set_mappings("mappings", &mappings_with_one_mapper("available"));

        assert!(target.mapping.load().is_none(), "an unknown mapping id must not attach another mapping");
    }

    #[test]
    fn set_mapping_path_stores_resolved_path_in_paths() {
        let app_config = test_app_config_with_target(target_with_mapping_id("map1"));
        app_config.set_mapping_path(Some("custom/mappings.yaml"));
        let stored = app_config.paths.load().mapping_file_path.clone();
        assert!(stored.is_some(), "mapping file path should be stored");
        assert!(
            stored.as_deref().unwrap_or_default().contains("custom/mappings.yaml"),
            "stored path should contain requested relative mapping path, got {stored:?}"
        );
    }

    #[test]
    fn set_template_path_stores_resolved_path_in_paths() {
        let app_config = test_app_config_with_target(target_with_mapping_id("map1"));
        app_config.set_template_path(Some("custom/templates.yaml"));
        let stored = app_config.paths.load().template_file_path.clone();
        assert!(stored.is_some(), "template file path should be stored");
        assert!(
            stored.as_deref().unwrap_or_default().contains("custom/templates.yaml"),
            "stored path should contain requested relative template path, got {stored:?}"
        );
    }

    #[test]
    fn set_mapping_path_unchanged_value_does_not_reallocate_paths() {
        let app_config = test_app_config_with_target(target_with_mapping_id("map1"));
        app_config.set_mapping_path(Some("mappings.yaml"));
        let pointer_before = Arc::as_ptr(&app_config.paths.load()).cast::<u8>();
        // Calling with the same value must not allocate a new ConfigPaths.
        app_config.set_mapping_path(Some("mappings.yaml"));
        let pointer_after = Arc::as_ptr(&app_config.paths.load()).cast::<u8>();
        assert_eq!(pointer_before, pointer_after, "unchanged path must not reallocate");
    }

    #[test]
    fn startup_publish_tolerates_a_duplicate_music_password_but_saves_do_not() {
        let dto = shared::model::ApiProxyConfigDto {
            user: vec![shared::model::TargetUserDto {
                target: "main".to_string(),
                credentials: vec![
                    shared::model::ProxyUserCredentialsDto {
                        username: "alice".to_string(),
                        password: "alicepass".to_string(),
                        subsonic_password: Some("musicpass".to_string()),
                        ..Default::default()
                    },
                    shared::model::ProxyUserCredentialsDto {
                        username: "mallory".to_string(),
                        password: "mallorypass".to_string(),
                        subsonic_password: Some("musicpass".to_string()),
                        ..Default::default()
                    },
                ],
            }],
            ..Default::default()
        };
        let duplicate = ApiProxyConfig::from(&dto);
        let app_config = test_app_config_with_target(target_with_mapping_id("map1"));
        let err =
            app_config.set_api_proxy(duplicate.clone()).expect_err("a save-side publish must reject the duplicate");
        assert!(err.to_string().contains("subsonic_password"), "{err}");
        assert!(app_config.api_proxy.load_full().is_none(), "a rejected publish must not go live");

        app_config
            .set_api_proxy_at_startup(duplicate)
            .expect("startup must tolerate an existing duplicate instead of exiting");
        let published = app_config.api_proxy.load_full().expect("startup publish stores the config");
        assert_eq!(published.user[0].credentials.len(), 2);
    }

    #[test]
    fn duplicate_music_id_is_rejected_on_save_but_tolerated_at_startup() {
        let dto = shared::model::ApiProxyConfigDto {
            user: vec![shared::model::TargetUserDto {
                target: "main".to_string(),
                credentials: vec![
                    shared::model::ProxyUserCredentialsDto {
                        username: "alice".to_string(),
                        password: "alicepass".to_string(),
                        music_id: Some("shared-id".to_string()),
                        ..Default::default()
                    },
                    shared::model::ProxyUserCredentialsDto {
                        username: "mallory".to_string(),
                        password: "mallorypass".to_string(),
                        music_id: Some(" shared-id ".to_string()),
                        ..Default::default()
                    },
                ],
            }],
            ..Default::default()
        };
        let duplicate = ApiProxyConfig::from(&dto);
        let app_config = test_app_config_with_target(target_with_mapping_id("map1"));
        let err = app_config.set_api_proxy(duplicate.clone()).expect_err("a save must reject the duplicate music id");
        assert!(err.to_string().contains("music_id"), "{err}");
        assert!(app_config.api_proxy.load_full().is_none(), "a rejected publish must not go live");

        app_config
            .set_api_proxy_at_startup(duplicate)
            .expect("startup tolerates an existing duplicate instead of exiting");
    }

    #[test]
    fn music_prefix_username_publishes_on_save_and_startup() {
        let dto = shared::model::ApiProxyConfigDto {
            user: vec![shared::model::TargetUserDto {
                target: "main".to_string(),
                credentials: vec![
                    shared::model::ProxyUserCredentialsDto {
                        username: "alice".to_string(),
                        password: "alicepass".to_string(),
                        ..Default::default()
                    },
                    shared::model::ProxyUserCredentialsDto {
                        username: "music:evil".to_string(),
                        password: "evilpass".to_string(),
                        ..Default::default()
                    },
                ],
            }],
            ..Default::default()
        };
        let candidate = ApiProxyConfig::from(&dto);
        let app_config = test_app_config_with_target(target_with_mapping_id("map1"));
        app_config
            .validate_api_proxy_candidate(&candidate)
            .expect("an existing music: username must stay valid on save");
        app_config.set_api_proxy(candidate.clone()).expect("a music: username publishes on save");
        assert!(app_config.api_proxy.load_full().is_some(), "the publish went live");
        let startup_config = test_app_config_with_target(target_with_mapping_id("map1"));
        startup_config
            .set_api_proxy_at_startup(candidate)
            .expect("an existing music: username must not fail the startup");
    }

    #[test]
    fn music_prefix_username_without_id_does_not_collide_with_matching_id() {
        // A `music:` username is just a username. Without a music id
        // the account has no music state key, so it cannot collide
        // with the account whose music id is `shared`.
        let dto = shared::model::ApiProxyConfigDto {
            user: vec![shared::model::TargetUserDto {
                target: "main".to_string(),
                credentials: vec![
                    shared::model::ProxyUserCredentialsDto {
                        username: "music:shared".to_string(),
                        password: "sharedpass".to_string(),
                        ..Default::default()
                    },
                    shared::model::ProxyUserCredentialsDto {
                        username: "alice".to_string(),
                        password: "alicepass".to_string(),
                        music_id: Some("shared".to_string()),
                        ..Default::default()
                    },
                ],
            }],
            ..Default::default()
        };
        let candidate = ApiProxyConfig::from(&dto);
        let app_config = test_app_config_with_target(target_with_mapping_id("map1"));
        app_config
            .validate_api_proxy_candidate(&candidate)
            .expect("a music: username without an id stays valid on save");
        app_config.set_api_proxy(candidate.clone()).expect("the candidate publishes on save");
        assert!(app_config.api_proxy.load_full().is_some(), "the publish went live");
        let startup_config = test_app_config_with_target(target_with_mapping_id("map1"));
        startup_config.set_api_proxy_at_startup(candidate).expect("startup publishes the same candidate");
        assert!(startup_config.api_proxy.load_full().is_some(), "the startup publish stores the config");
    }

    fn strm_target_for_alice() -> Arc<ConfigTarget> {
        let mut target = (*target_with_mapping_id("map1")).clone();
        target.output = vec![TargetOutput::Strm(crate::model::StrmTargetOutput {
            directory: "out".to_string(),
            username: Some("alice".to_string()),
            style: shared::model::StrmExportStyle::default(),
            flags: crate::model::StrmTargetFlagsSet::default(),
            strm_props: None,
            filter: None,
            probe_probe_size_bytes: None,
            probe_analyze_duration: None,
        })];
        Arc::new(target)
    }

    fn api_proxy_with_users(users: &[(&str, Option<&str>)]) -> ApiProxyConfig {
        let dto = shared::model::ApiProxyConfigDto {
            user: vec![shared::model::TargetUserDto {
                target: "target".to_string(),
                credentials: users
                    .iter()
                    .map(|(username, music_password)| shared::model::ProxyUserCredentialsDto {
                        username: (*username).to_string(),
                        password: format!("{username}-pass"),
                        subsonic_password: music_password.map(ToString::to_string),
                        ..Default::default()
                    })
                    .collect(),
            }],
            ..Default::default()
        };
        ApiProxyConfig::from(&dto)
    }

    fn live_usernames(app_config: &AppConfig) -> Vec<String> {
        app_config
            .api_proxy
            .load()
            .as_ref()
            .map(|proxy| {
                proxy
                    .user
                    .iter()
                    .flat_map(|target| target.credentials.iter().map(|user| user.username.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn rejected_candidate_publish_keeps_the_live_config_unchanged() {
        let app_config = test_app_config_with_target(strm_target_for_alice());
        app_config.set_api_proxy(api_proxy_with_users(&[("alice", None)])).expect("valid candidate publishes");

        let without_alice = api_proxy_with_users(&[("bob", None)]);
        let validation_err = app_config
            .validate_api_proxy_candidate(&without_alice)
            .expect_err("pure validation must reject the candidate without the STRM user");
        assert!(validation_err.to_string().contains("alice"), "{validation_err}");
        assert_eq!(live_usernames(&app_config), vec!["alice"], "pure validation must not publish");
        let err = app_config.set_api_proxy(without_alice).expect_err("candidate without the STRM user must fail");
        assert!(err.to_string().contains("alice"), "{err}");
        assert_eq!(live_usernames(&app_config), vec!["alice"], "rejected candidate must not go live");
    }

    #[test]
    fn save_publish_allows_a_preexisting_duplicate_but_rejects_a_new_collision() {
        let app_config = test_app_config_with_target(target_with_mapping_id("map1"));
        let duplicate = api_proxy_with_users(&[("alice", Some("musicpass")), ("mallory", Some("musicpass"))]);
        app_config.set_api_proxy_at_startup(duplicate.clone()).expect("startup tolerates the duplicate");

        app_config
            .set_api_proxy(duplicate)
            .expect("an edit that adds no new collision keeps the pre-existing duplicate editable");

        let new_collision = api_proxy_with_users(&[
            ("alice", Some("musicpass")),
            ("mallory", Some("musicpass")),
            ("bob", Some("musicpass")),
        ]);
        let err = app_config.set_api_proxy(new_collision).expect_err("a new collision must fail");
        assert!(err.to_string().contains("duplicate value for user 'bob'"), "the joining user is named, got: {err}");
        assert_eq!(live_usernames(&app_config).len(), 2, "rejected candidate must not go live");

        let repaired = api_proxy_with_users(&[("alice", Some("musicpass")), ("mallory", Some("otherpass"))]);
        app_config.set_api_proxy(repaired).expect("removing the duplicate publishes");
        assert_eq!(live_usernames(&app_config), vec!["alice", "mallory"]);
    }

    #[test]
    fn repairing_one_member_of_a_three_way_duplicate_publishes() {
        let app_config = test_app_config_with_target(target_with_mapping_id("map1"));
        let duplicate = api_proxy_with_users(&[
            ("alice", Some("sharedpass")),
            ("bob", Some("sharedpass")),
            ("carol", Some("sharedpass")),
        ]);
        app_config.set_api_proxy_at_startup(duplicate).expect("startup tolerates the three-way duplicate");

        let repaired = api_proxy_with_users(&[
            ("alice", Some("sharedpass")),
            ("bob", Some("sharedpass")),
            ("carol", Some("ownpass")),
        ]);
        app_config.set_api_proxy(repaired).expect("moving one member out of the duplicate group publishes");
        assert_eq!(live_usernames(&app_config), vec!["alice", "bob", "carol"]);

        let shrunk = api_proxy_with_users(&[("alice", Some("sharedpass")), ("bob", Some("sharedpass"))]);
        app_config.set_api_proxy(shrunk).expect("deleting the repaired member publishes");

        let joined = api_proxy_with_users(&[
            ("alice", Some("sharedpass")),
            ("bob", Some("sharedpass")),
            ("dave", Some("sharedpass")),
        ]);
        let err = app_config.set_api_proxy(joined).expect_err("a new member joining the group must fail");
        assert!(err.to_string().contains("duplicate value for user 'dave'"), "the joining user is named, got: {err}");
        assert_eq!(live_usernames(&app_config), vec!["alice", "bob"]);
    }

    #[test]
    fn rewrite_secret_disabled_and_empty_never_yields_zero_key() {
        let mut app_config = test_app_config_with_target(target_with_mapping_id("map1"));
        let process_secret = shared::defaults::generate_default_encrypt_secret().expect("random secret");
        app_config.encrypt_secret = process_secret;

        for raw_secret in ["", "not-valid-hex"] {
            let dto = shared::model::ConfigDto {
                reverse_proxy: Some(shared::model::ReverseProxyConfigDto {
                    resource_rewrite_disabled: true,
                    rewrite_secret: raw_secret.to_string(),
                    ..Default::default()
                }),
                ..shared::model::ConfigDto::default()
            };
            app_config.config.store(Arc::new(Config::from(&dto)));

            let derived = app_config.get_encrypt_secret();
            assert_ne!(derived, [0u8; 16], "derived key must never be all zero for '{raw_secret}'");
            assert_eq!(derived, process_secret);

            let forged = shared::utils::seal_web_ui_resource_url(&[0u8; 16], "http://127.0.0.1/secret");
            assert!(
                shared::utils::open_web_ui_resource_url(&derived, &forged).is_err(),
                "token signed with zero key must be rejected"
            );
        }
    }
}
