use super::{
    alias_pool_has_min, alias_pool_remove_expired, aliases_need_sort_config, apply_clock_skew, collect_accounts,
    count_enabled_proxy_users, count_valid_accounts_at, ensure_alias_pool_min, extract_account_creds_from_input,
    fetch_root_user_api_info, is_expiring_with_offset_at, load_panel_api_time_cache, panel_account_info,
    panel_api_time_cache_path, panel_client_adult_content, panel_client_info, panel_client_info_raw, panel_client_new,
    panel_client_renew, parse_cached_tz, parse_panel_api_provisioning_offset_secs, persist_panel_api_time_cache,
    resolve_alias_pool_min, resolve_panel_api_optional_flags, resolve_panel_expire_mode, root_counts_towards_pool,
    root_counts_towards_pool_at, sort_account_aliases_keep_root_first, time::PanelApiExpireMode,
    validate_panel_api_config, wait_for_panel_api_account_ready, AccountCredentials, PanelApiOptionalFlags,
    PanelApiOptionalFlagsSet, PanelApiTimeCacheEntry, PanelApiTimeContext,
};
use crate::{
    api::{
        internal_csv::{
            csv_patch_batch_append, csv_patch_batch_remove_expired, csv_patch_batch_sort_by_exp_date,
            csv_patch_batch_update_credentials, csv_patch_batch_update_exp_date,
        },
        model::AppState,
        source_yml_patch::{
            derive_unique_alias_name_set, execute_account_source_patches, resolve_provisioned_account_base_url,
            SourcesYmlPatch,
        },
    },
    model::{is_input_expired_at, ConfigInput, PanelApiConfig, ProxyRoute},
    repository::{get_csv_file_path, AliasExpDateSortOrder},
    utils::debug_if_enabled,
};
use chrono_tz::Tz;
use jsonwebtoken::get_current_timestamp;
use log::warn;
use shared::{error::TuliproxError, model::InputType, utils::sanitize_sensitive_info};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Route of the account whose credentials the account info request sends; the input route when
/// there is no account.
pub(super) fn account_info_route(
    snapshot: &crate::model::ProxySnapshot,
    input: &ConfigInput,
    accounts: &[AccountCredentials],
) -> Result<crate::model::ProxyRoute, TuliproxError> {
    accounts.first().map_or_else(
        || snapshot.route_for_account(input, None),
        |account| snapshot.route_for_account(input, Some(account.name.as_ref())),
    )
}

pub(super) fn refresh_internal_sources(app_state: &Arc<AppState>) {
    app_state.active_provider.update_config(&app_state.app_config);
    if let Err(err) = crate::api::model::reload_proxy_assignments(&app_state.http_clients, &app_state.app_config) {
        warn!("Failed to reload proxy assignments after internal source refresh: {err}");
    }
}

pub(super) fn should_reload_sources_after_internal_write(app_state: &AppState) -> bool {
    !app_state.app_config.config.load().config_hot_reload
}

pub(super) fn resolve_batch_alias_path(batch_url: Option<&str>) -> Result<Option<PathBuf>, TuliproxError> {
    let Some(batch_url) = batch_url.filter(|url| !url.trim().is_empty()) else {
        return Ok(None);
    };
    get_csv_file_path(batch_url).map(Some).map_err(|err| TuliproxError::ConfigInput(format!("{err}")))
}

fn batch_type_for(input_type: InputType) -> InputType {
    if input_type == InputType::Xtream {
        InputType::XtreamBatch
    } else if input_type == InputType::M3u {
        InputType::M3uBatch
    } else {
        input_type
    }
}

#[derive(Debug, Clone)]
struct AccountTarget {
    name: Arc<str>,
    is_root: bool,
}

fn target_for(input_name: &Arc<str>, account: &AccountCredentials) -> AccountTarget {
    AccountTarget { name: Arc::clone(&account.name), is_root: &account.name == input_name }
}

fn root_target(input_name: &Arc<str>) -> AccountTarget { AccountTarget { name: Arc::clone(input_name), is_root: true } }

#[derive(Debug, Clone, Copy)]
struct RootRefreshDecision {
    missing: bool,
    expired: bool,
    expiring: bool,
}

impl RootRefreshDecision {
    fn should_refresh(self) -> bool { self.missing || self.expired || self.expiring }

    fn park_old_root(self) -> bool { self.expiring && !self.expired && !self.missing }
}

fn root_refresh_decision(exp_date: Option<i64>, now: u64, offset_secs: u64) -> RootRefreshDecision {
    let deadline = now.saturating_add(offset_secs);
    let expired = match exp_date {
        Some(ts) => u64::try_from(ts).map_or(true, |exp_ts| exp_ts <= now),
        None => false,
    };
    let expiring = match exp_date {
        Some(ts) => u64::try_from(ts).map_or(true, |exp_ts| exp_ts > now && exp_ts <= deadline),
        None => false,
    };
    RootRefreshDecision { missing: exp_date.is_none(), expired, expiring }
}

fn desired_alias_count(min_pool: Option<u16>, root_valid: bool, alias_total: usize) -> u16 {
    min_pool
        .filter(|min| *min > 0)
        .map_or_else(|| u16::try_from(alias_total).unwrap_or(u16::MAX), |min| min.saturating_sub(u16::from(root_valid)))
}

#[derive(Debug, Default)]
struct AliasPlan {
    refresh: Vec<usize>,
    valid_beyond_offset: usize,
    expiring: usize,
    expired: usize,
}

fn alias_refresh_plan(
    accounts: &[AccountCredentials],
    input_name: &Arc<str>,
    now: u64,
    offset_secs: u64,
    desired_aliases: u16,
    provisioning_enabled: bool,
) -> AliasPlan {
    let deadline = now.saturating_add(offset_secs);
    let is_expiring = |exp_date: Option<i64>| is_expiring_with_offset_at(exp_date, offset_secs, now);
    let is_expired = |exp_date: Option<i64>| is_input_expired_at(exp_date, now);
    let expiring = accounts.iter().filter(|a| a.name != *input_name && is_expiring(a.exp_date)).count();
    let expired = accounts.iter().filter(|a| a.name != *input_name && is_expired(a.exp_date)).count();
    let valid_beyond_offset = accounts
        .iter()
        .filter(|a| {
            if a.name == *input_name || is_expired(a.exp_date) {
                return false;
            }
            match a.exp_date {
                Some(ts) => u64::try_from(ts).is_ok_and(|exp_ts| exp_ts > deadline),
                None => false,
            }
        })
        .count();
    let mut plan = AliasPlan { refresh: Vec::new(), valid_beyond_offset, expiring, expired };
    if !provisioning_enabled {
        return plan;
    }
    let mut candidates: Vec<usize> = accounts
        .iter()
        .enumerate()
        .filter(|(_, a)| {
            if a.name == *input_name || is_expired(a.exp_date) {
                return false;
            }
            match a.exp_date {
                None => true,
                Some(ts) => u64::try_from(ts).map_or(true, |exp_ts| exp_ts <= deadline),
            }
        })
        .map(|(idx, _)| idx)
        .collect();
    candidates.sort_by_key(|idx| match accounts[*idx].exp_date {
        None => (0_u8, i64::MIN),
        Some(ts) => (1_u8, ts),
    });
    let beyond_u16 = u16::try_from(valid_beyond_offset).unwrap_or(u16::MAX);
    let needed = desired_aliases.saturating_sub(beyond_u16);
    plan.refresh = candidates.into_iter().take(usize::from(needed)).collect();
    plan
}

fn merged_time_context(
    root_exp_date: Option<i64>,
    panel_expire_raw: Option<&str>,
    server_tz: Option<Tz>,
    skew_secs: Option<i64>,
    cached: Option<&PanelApiTimeCacheEntry>,
) -> (PanelApiExpireMode, Option<Tz>, Option<i64>) {
    let mut expire_mode = resolve_panel_expire_mode(root_exp_date, panel_expire_raw, server_tz);
    let mut server_tz = server_tz;
    let mut skew_secs = skew_secs.or_else(|| cached.and_then(|entry| entry.skew_secs));
    if root_exp_date.is_none() {
        if let Some(cached) = cached {
            expire_mode = cached.expire_mode;
            if server_tz.is_none() {
                server_tz = parse_cached_tz(cached.server_tz.clone());
            }
            if skew_secs.is_none() {
                skew_secs = cached.skew_secs;
            }
        }
    }
    (expire_mode, server_tz, skew_secs)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProvisionKind {
    Root,
    Alias,
}

enum RenewNewOutcome {
    Renewed,
    Created { username: String, password: String, base_url: Option<String> },
    Unchanged,
}

struct BootSync<'a> {
    app_state: &'a Arc<AppState>,
    input: &'a Arc<ConfigInput>,
    panel_cfg: &'a PanelApiConfig,
    input_route: ProxyRoute,
    sources_path: &'a Path,
    csv_path: Option<PathBuf>,
    optional: PanelApiOptionalFlagsSet,
    time_ctx: Option<PanelApiTimeContext>,
    effective_now: u64,
    offset_secs: u64,
    min_pool: Option<u16>,
    enabled_users: usize,
    accounts: Vec<AccountCredentials>,
    existing_names: HashSet<Arc<str>>,
    newly_created_accounts: Vec<AccountCredentials>,
    patches: Vec<SourcesYmlPatch>,
    pending_sources_yml: bool,
    source_yml_sort_requested: bool,
    any_change: bool,
    provisioned_root: u16,
    provisioned_aliases: u16,
}

impl BootSync<'_> {
    #[allow(clippy::too_many_arguments)]
    fn record_panel_account_info(
        &self,
        account_name: &str,
        username: &str,
        password: &str,
        status: Option<shared::model::ProxyUserStatus>,
        exp_date: Option<i64>,
        max_connections: Option<u16>,
        active_connections: Option<u32>,
    ) {
        let url = self
            .input
            .account_slots()
            .find(|slot| slot.name.as_ref() == account_name)
            .map_or(self.input.url.as_str(), |slot| slot.url);
        let identity = shared::model::ProviderAccountIdentity::new(url, Some(username), Some(password));
        self.app_state.record_provider_account_observation(
            Some(&self.input.name),
            account_name,
            identity,
            crate::repository::ProviderAccountObservationCommit {
                status,
                exp_date,
                max_connections,
                active_connections,
                source: shared::model::ProviderAccountInfoSource::Panel,
                observed_at: chrono::Utc::now().timestamp(),
            },
        );
    }

    async fn fetch_client_info_and_record(
        &self,
        route: &ProxyRoute,
        account_name: &str,
        username: &str,
        password: &str,
    ) -> Result<Option<i64>, TuliproxError> {
        let info = panel_client_info(
            self.app_state.as_ref(),
            self.panel_cfg,
            route,
            username,
            password,
            self.time_ctx.as_ref(),
        )
        .await?;
        self.record_panel_account_info(
            account_name,
            username,
            password,
            info.status,
            info.exp_date,
            info.max_connections,
            info.active_connections,
        );
        Ok(info.exp_date)
    }

    fn renew_enabled(&self) -> bool { self.optional.contains(PanelApiOptionalFlags::ClientRenew) }

    fn new_enabled(&self) -> bool { self.optional.contains(PanelApiOptionalFlags::ClientNew) }

    fn adult_enabled(&self) -> bool { self.optional.contains(PanelApiOptionalFlags::AdultContent) }

    fn provisioning_enabled(&self) -> bool { self.renew_enabled() || self.new_enabled() }

    async fn persist_expiry(
        &mut self,
        target: &AccountTarget,
        old: (&str, &str),
        active: (&str, &str),
        creds_changed: bool,
        exp: i64,
    ) -> Result<(), TuliproxError> {
        if let Some(csv_path) = self.csv_path.as_ref() {
            let csv_lock = self.app_state.app_config.file_locks.write_lock(csv_path).await;
            if creds_changed {
                csv_patch_batch_update_credentials(
                    self.app_state,
                    &csv_lock,
                    self.input.input_type,
                    csv_path,
                    &target.name,
                    old.0,
                    old.1,
                    active.0,
                    active.1,
                    Some(exp),
                )
                .await?;
            } else {
                csv_patch_batch_update_exp_date(
                    self.app_state,
                    &csv_lock,
                    self.input.input_type,
                    csv_path,
                    &target.name,
                    old.0,
                    old.1,
                    exp,
                )
                .await?;
            }
            self.any_change = true;
        } else if creds_changed && target.is_root {
            self.patches.push(SourcesYmlPatch::UpdateRootCredentials {
                input_name: Arc::clone(&self.input.name),
                username: active.0.to_string(),
                password: active.1.to_string(),
                exp_date: Some(exp),
            });
            self.pending_sources_yml = true;
        } else if creds_changed {
            self.patches.push(SourcesYmlPatch::UpdateAliasCredentials {
                input_name: Arc::clone(&self.input.name),
                alias_name: Arc::clone(&target.name),
                username: active.0.to_string(),
                password: active.1.to_string(),
                exp_date: Some(exp),
            });
            self.pending_sources_yml = true;
        } else {
            self.patches.push(SourcesYmlPatch::UpdatePanelAccountExpiry {
                input_name: Arc::clone(&self.input.name),
                account_name: Arc::clone(&target.name),
                exp_date: exp,
            });
            self.pending_sources_yml = true;
        }
        Ok(())
    }

    async fn write_new_root_credentials(&mut self, old: (&str, &str), new: (&str, &str)) -> Result<(), TuliproxError> {
        if let Some(csv_path) = self.csv_path.as_ref() {
            let csv_lock = self.app_state.app_config.file_locks.write_lock(csv_path).await;
            csv_patch_batch_update_credentials(
                self.app_state,
                &csv_lock,
                self.input.input_type,
                csv_path,
                &self.input.name,
                old.0,
                old.1,
                new.0,
                new.1,
                None,
            )
            .await?;
            self.any_change = true;
        } else {
            self.patches.push(SourcesYmlPatch::UpdateRootCredentials {
                input_name: Arc::clone(&self.input.name),
                username: new.0.to_string(),
                password: new.1.to_string(),
                exp_date: None,
            });
            self.pending_sources_yml = true;
        }
        Ok(())
    }

    async fn append_account(
        &mut self,
        alias_name: &str,
        base_url: &str,
        username: &str,
        password: &str,
        exp_date: Option<i64>,
    ) -> Result<(), TuliproxError> {
        if let Some(csv_path) = self.csv_path.as_ref() {
            let csv_lock = self.app_state.app_config.file_locks.write_lock(csv_path).await;
            csv_patch_batch_append(
                self.app_state,
                &csv_lock,
                csv_path,
                batch_type_for(self.input.input_type),
                alias_name,
                base_url,
                username,
                password,
                exp_date,
            )
            .await?;
            self.any_change = true;
        } else {
            self.patches.push(SourcesYmlPatch::AddAlias {
                input_name: Arc::clone(&self.input.name),
                alias_name: Arc::from(alias_name),
                base_url: base_url.to_string(),
                username: username.to_string(),
                password: password.to_string(),
                exp_date,
            });
            self.pending_sources_yml = true;
        }
        Ok(())
    }

    async fn apply_adult_content(&mut self, route: &ProxyRoute, creds: (&str, &str), fail_suffix: &str) {
        if !self.adult_enabled() {
            return;
        }
        if let Err(err) = panel_client_adult_content(self.app_state.as_ref(), self.panel_cfg, route, Some(creds)).await
        {
            debug_if_enabled!(
                "panel_api client_adult_content failed for {}: {}",
                fail_suffix,
                sanitize_sensitive_info(&err.to_string())
            );
        }
    }
}

impl BootSync<'_> {
    async fn provision_renew_or_new(
        &mut self,
        kind: ProvisionKind,
        subject: &str,
        renew_route: &ProxyRoute,
        old: (&str, &str),
    ) -> RenewNewOutcome {
        if self.renew_enabled() {
            match panel_client_renew(self.app_state.as_ref(), self.panel_cfg, renew_route, old.0, old.1).await {
                Ok(()) => return RenewNewOutcome::Renewed,
                Err(err) => {
                    let err_text = err.to_string();
                    let failure = sanitize_sensitive_info(&err_text);
                    match kind {
                        ProvisionKind::Root => debug_if_enabled!(
                            "panel_api client_renew failed for root {}: {}",
                            sanitize_sensitive_info(&self.input.name),
                            failure
                        ),
                        ProvisionKind::Alias => debug_if_enabled!(
                            "panel_api client_renew failed for alias {}: {}",
                            sanitize_sensitive_info(subject),
                            failure
                        ),
                    }
                }
            }
        }
        if !self.new_enabled() {
            return RenewNewOutcome::Unchanged;
        }
        match panel_client_new(self.app_state.as_ref(), self.panel_cfg, &self.input_route).await {
            Ok((username, password, base_url)) => RenewNewOutcome::Created { username, password, base_url },
            Err(err) => {
                let err_text = err.to_string();
                let failure = sanitize_sensitive_info(&err_text);
                match kind {
                    ProvisionKind::Root => debug_if_enabled!(
                        "panel_api client_new failed for root {}: {}",
                        sanitize_sensitive_info(&self.input.name),
                        failure
                    ),
                    ProvisionKind::Alias => debug_if_enabled!(
                        "panel_api client_new failed for input {}: {}",
                        sanitize_sensitive_info(&self.input.name),
                        failure
                    ),
                }
                RenewNewOutcome::Unchanged
            }
        }
    }

    async fn park_old_root_as_alias(&mut self, old: (&str, &str), root_exp_date: Option<i64>) {
        let base_url = resolve_provisioned_account_base_url(self.input.url.as_str(), None, old.0, old.1);
        let alias_name = derive_unique_alias_name_set(&self.existing_names, &self.input.name, old.0);
        self.existing_names.insert(alias_name.clone().into());
        if let Err(err) = self.append_account(&alias_name, &base_url, old.0, old.1, root_exp_date).await {
            debug_if_enabled!(
                "panel_api boot/update failed to park old root as csv alias {}: {}",
                sanitize_sensitive_info(&alias_name),
                err
            );
        }
        self.accounts.push(AccountCredentials {
            name: alias_name.clone().into(),
            username: old.0.to_string(),
            password: old.1.to_string(),
            exp_date: root_exp_date,
        });
        debug_if_enabled!(
            "panel_api boot/update parked old root credentials for input {} as new alias (exp_date={:?})",
            sanitize_sensitive_info(&self.input.name),
            root_exp_date
        );
    }

    async fn persist_root_refreshed_expiry(
        &mut self,
        root_idx: usize,
        old: (&str, &str),
        active: (&str, &str),
        creds_changed: bool,
        refreshed_exp: Option<i64>,
    ) {
        let Some(new_exp) = refreshed_exp else { return };
        let target = root_target(&self.input.name);
        let result = self.persist_expiry(&target, old, active, creds_changed, new_exp).await;
        match result {
            Ok(()) => {
                if let Some(account) = self.accounts.get_mut(root_idx) {
                    account.exp_date = Some(new_exp);
                }
            }
            Err(err) => debug_if_enabled!(
                "panel_api boot/update failed to persist root exp_date to csv for {}: {}",
                sanitize_sensitive_info(&self.input.name),
                err
            ),
        }
    }

    async fn apply_root_outcome(
        &mut self,
        root_idx: usize,
        outcome: RenewNewOutcome,
        old: (&str, &str),
        park_old_root: bool,
        root_exp_date: Option<i64>,
    ) -> (String, String, bool) {
        match outcome {
            RenewNewOutcome::Renewed => {
                self.provisioned_root = 1;
                (old.0.to_string(), old.1.to_string(), false)
            }
            RenewNewOutcome::Created { username: new_username, password: new_password, .. } => {
                self.provisioned_root = 1;
                if park_old_root {
                    self.park_old_root_as_alias(old, root_exp_date).await;
                }
                if let Err(err) = self.write_new_root_credentials(old, (&new_username, &new_password)).await {
                    debug_if_enabled!(
                        "panel_api boot/update failed to persist new root credentials to csv for {}: {}",
                        sanitize_sensitive_info(&self.input.name),
                        err
                    );
                }
                self.accounts[root_idx].username.clone_from(&new_username);
                self.accounts[root_idx].password.clone_from(&new_password);
                (new_username, new_password, true)
            }
            RenewNewOutcome::Unchanged => (old.0.to_string(), old.1.to_string(), false),
        }
    }

    async fn refresh_root(&mut self) {
        let Some(root_idx) = self.accounts.iter().position(|account| account.name == self.input.name) else {
            debug_if_enabled!(
                "panel_api boot/update skipped root provisioning for input {}: missing credentials",
                sanitize_sensitive_info(&self.input.name)
            );
            return;
        };
        let root_exp_date = self.accounts[root_idx].exp_date;
        let decision = root_refresh_decision(root_exp_date, self.effective_now, self.offset_secs);
        let root_exp_display = root_exp_date.map_or_else(|| "None".to_string(), |ts| ts.to_string());
        debug_if_enabled!(
            "panel_api boot/update root status for input {} (offset={}s): exp_date={}, expired={}, expiring(offset)={}",
            sanitize_sensitive_info(&self.input.name),
            self.offset_secs,
            root_exp_display,
            decision.expired,
            decision.expiring
        );
        if !decision.should_refresh() {
            return;
        }
        if !self.provisioning_enabled() {
            debug_if_enabled!(
                "panel_api boot/update skipped root refresh for input {}: client_new/client_renew disabled",
                sanitize_sensitive_info(&self.input.name)
            );
            return;
        }
        let old_username = self.accounts[root_idx].username.clone();
        let old_password = self.accounts[root_idx].password.clone();
        debug_if_enabled!(
            "panel_api boot/update refreshing root account {} for input {} (exp_date={}, offset={}s)",
            sanitize_sensitive_info(&old_username),
            sanitize_sensitive_info(&self.input.name),
            root_exp_display,
            self.offset_secs
        );
        let input_name = self.input.name.to_string();
        let outcome = self
            .provision_renew_or_new(
                ProvisionKind::Root,
                &input_name,
                &self.input_route.clone(),
                (&old_username, &old_password),
            )
            .await;
        let (active_username, active_password, creds_changed) = self
            .apply_root_outcome(
                root_idx,
                outcome,
                (&old_username, &old_password),
                decision.park_old_root(),
                root_exp_date,
            )
            .await;
        let adult_suffix = format!("root {}", sanitize_sensitive_info(&self.input.name));
        self.apply_adult_content(&self.input_route.clone(), (&active_username, &active_password), &adult_suffix).await;
        let refreshed_exp = self
            .fetch_client_info_and_record(
                &self.input_route,
                &self.input.name,
                active_username.as_str(),
                active_password.as_str(),
            )
            .await
            .ok()
            .flatten();
        let ready = wait_for_panel_api_account_ready(
            self.app_state,
            self.input.as_ref(),
            self.panel_cfg,
            &self.input.name,
            active_username.as_str(),
            active_password.as_str(),
            None,
        )
        .await;
        if !ready {
            debug_if_enabled!(
                "panel_api boot/update probe timeout for root {}; skipping exp_date refresh",
                sanitize_sensitive_info(&self.input.name)
            );
            return;
        }
        self.persist_root_refreshed_expiry(
            root_idx,
            (&old_username, &old_password),
            (&active_username, &active_password),
            creds_changed,
            refreshed_exp,
        )
        .await;
    }
}

impl BootSync<'_> {
    async fn refresh_all_expiries(&mut self) {
        for idx in 0..self.accounts.len() {
            let account = self.accounts[idx].clone();
            let Ok(acct_selection) = self.app_state.route_for_account(self.input, Some(account.name.as_ref())) else {
                debug_if_enabled!(
                    "panel_api client_info skipped for {}: no proxy route",
                    sanitize_sensitive_info(&account.name)
                );
                continue;
            };
            let fetched = match self
                .fetch_client_info_and_record(&acct_selection, &account.name, &account.username, &account.password)
                .await
            {
                Ok(exp_date) => exp_date,
                Err(err) => {
                    debug_if_enabled!(
                        "panel_api client_info failed for {}: {}",
                        sanitize_sensitive_info(&account.name),
                        sanitize_sensitive_info(&err.to_string())
                    );
                    None
                }
            };
            let Some(new_exp) = fetched else { continue };
            if account.exp_date == Some(new_exp) {
                continue;
            }
            let target = target_for(&self.input.name, &account);
            let result = self
                .persist_expiry(
                    &target,
                    (&account.username, &account.password),
                    (&account.username, &account.password),
                    false,
                    new_exp,
                )
                .await;
            match result {
                Ok(()) => self.accounts[idx].exp_date = Some(new_exp),
                Err(err) => {
                    debug_if_enabled!("panel_api boot sync failed to persist exp_date to csv: {}", err);
                }
            }
        }
    }

    async fn load_time_context(&mut self) {
        if self.panel_cfg.alias_pool.is_some()
            && self.csv_path.is_none()
            && self.input.aliases.as_ref().is_some_and(|aliases| aliases_need_sort_config(aliases))
        {
            self.patches.push(SourcesYmlPatch::SortAliases {
                input_name: Arc::clone(&self.input.name),
                order: AliasExpDateSortOrder::NewestFirst,
            });
            self.pending_sources_yml = true;
            self.source_yml_sort_requested = true;
        }
        let cache_path = panel_api_time_cache_path(self.app_state.as_ref());
        let mut time_cache = load_panel_api_time_cache(self.app_state.as_ref(), &cache_path).await;
        let cached_entry = time_cache.inputs.get(self.input.name.as_ref()).cloned();
        if let Some((root_username, root_password)) = extract_account_creds_from_input(self.input.as_ref()) {
            self.load_root_time_context(
                &mut time_cache,
                &cache_path,
                cached_entry.as_ref(),
                &root_username,
                &root_password,
            )
            .await;
        } else if let Some(cached) = cached_entry.as_ref() {
            let server_tz = parse_cached_tz(cached.server_tz.clone());
            self.time_ctx = Some(PanelApiTimeContext { expire_mode: cached.expire_mode, server_tz });
            self.effective_now = apply_clock_skew(get_current_timestamp(), cached.skew_secs.unwrap_or_default());
            let server_tz_name = server_tz.as_ref().map_or("none", |tz| Tz::name(*tz));
            debug_if_enabled!(
                "panel_api time context fallback for input {}: expire_mode={:?}, tz={}, skew_secs={}",
                sanitize_sensitive_info(&self.input.name),
                cached.expire_mode,
                server_tz_name,
                cached.skew_secs.unwrap_or_default()
            );
        } else {
            debug_if_enabled!(
                "panel_api time context skipped for input {}: missing root credentials",
                sanitize_sensitive_info(&self.input.name)
            );
        }
    }

    async fn load_root_time_context(
        &mut self,
        time_cache: &mut super::time::PanelApiTimeCache,
        cache_path: &Path,
        cached_entry: Option<&PanelApiTimeCacheEntry>,
        root_username: &str,
        root_password: &str,
    ) {
        let user_info = fetch_root_user_api_info(self.app_state, self.input.as_ref()).await;
        let (root_exp_date, server_tz, skew_secs) = if let Ok(Some(info)) = user_info {
            self.record_panel_account_info(
                &self.input.name,
                root_username,
                root_password,
                None,
                info.exp_date,
                info.max_connections,
                info.active_connections,
            );
            let local_now = i64::try_from(get_current_timestamp()).unwrap_or(0);
            let skew_secs = info.server_now_ts.unwrap_or(local_now) - local_now;
            (info.exp_date, info.server_tz, Some(skew_secs))
        } else {
            (None, None, None)
        };
        let panel_expire_raw = match panel_client_info_raw(
            self.app_state.as_ref(),
            self.panel_cfg,
            &self.input_route,
            root_username,
            root_password,
        )
        .await
        {
            Ok(expire) => expire,
            Err(err) => {
                debug_if_enabled!(
                    "panel_api root client_info (raw) failed for {}: {}",
                    sanitize_sensitive_info(&self.input.name),
                    sanitize_sensitive_info(&err.to_string())
                );
                None
            }
        };
        let (expire_mode, server_tz, skew_secs) =
            merged_time_context(root_exp_date, panel_expire_raw.as_deref(), server_tz, skew_secs, cached_entry);
        self.time_ctx = Some(PanelApiTimeContext { expire_mode, server_tz });
        self.effective_now = apply_clock_skew(get_current_timestamp(), skew_secs.unwrap_or_default());
        time_cache.inputs.insert(
            self.input.name.to_string(),
            PanelApiTimeCacheEntry { expire_mode, server_tz: server_tz.map(|tz| tz.name().to_string()), skew_secs },
        );
        if let Err(err) = persist_panel_api_time_cache(self.app_state.as_ref(), cache_path, time_cache).await {
            debug_if_enabled!(
                "panel_api failed to persist time cache for {}: {}",
                sanitize_sensitive_info(&self.input.name),
                err
            );
        }
        let server_tz_name = server_tz.as_ref().map_or("none", |tz| Tz::name(*tz));
        debug_if_enabled!(
            "panel_api time context for input {}: expire_mode={:?}, tz={}, skew_secs={}",
            sanitize_sensitive_info(&self.input.name),
            expire_mode,
            server_tz_name,
            skew_secs.unwrap_or_default()
        );
    }
}

impl BootSync<'_> {
    async fn refresh_aliases(&mut self) {
        let log_pool = alias_pool_has_min(self.panel_cfg);
        self.enabled_users =
            if log_pool { count_enabled_proxy_users(self.app_state.as_ref(), &self.input.name) } else { 0 };
        let now = self.effective_now;
        let root_valid = root_counts_towards_pool_at(&self.accounts, &self.input.name, now);
        let alias_total = self.accounts.iter().filter(|a| a.name != self.input.name).count();
        let desired_aliases = desired_alias_count(self.min_pool, root_valid, alias_total);
        let plan = alias_refresh_plan(
            &self.accounts,
            &self.input.name,
            now,
            self.offset_secs,
            desired_aliases,
            self.provisioning_enabled(),
        );
        if log_pool {
            let alias_total_u16 = u16::try_from(alias_total).unwrap_or(u16::MAX);
            debug_if_enabled!(
                "panel_api boot/update provisioning aliases for input {} (offset={}s): desired={}, valid_beyond_offset={}, expiring(offset)={}, expired={}, refresh_planned(offset)={}, missing={}",
                sanitize_sensitive_info(&self.input.name),
                self.offset_secs,
                desired_aliases,
                plan.valid_beyond_offset,
                plan.expiring,
                plan.expired,
                plan.refresh.len(),
                desired_aliases.saturating_sub(alias_total_u16)
            );
        }
        if !plan.refresh.is_empty() {
            let selected = plan
                .refresh
                .iter()
                .filter_map(|idx| self.accounts.get(*idx))
                .map(|acct| sanitize_sensitive_info(&acct.name).to_string())
                .collect::<Vec<_>>()
                .join(",");
            debug_if_enabled!(
                "panel_api boot/update alias refresh plan for input {}: selected={}",
                sanitize_sensitive_info(&self.input.name),
                selected
            );
        }
        for idx in plan.refresh {
            self.refresh_one_alias(idx).await;
        }
        if !self.newly_created_accounts.is_empty() {
            self.accounts.append(&mut self.newly_created_accounts);
        }
    }

    async fn refresh_one_alias(&mut self, idx: usize) {
        let Some(account) = self.accounts.get(idx).cloned() else { return };
        let account_name = Arc::clone(&account.name);
        let Ok(acct_selection) = self.app_state.route_for_account(self.input, Some(account_name.as_ref())) else {
            warn!(
                "panel_api alias account {} has no proxy route; it is not refreshed",
                sanitize_sensitive_info(&account_name)
            );
            return;
        };
        let old_username = account.username.clone();
        let old_password = account.password.clone();
        debug_if_enabled!(
            "panel_api boot/update refreshing alias account {} for input {} (exp_date={:?}, offset={}s)",
            sanitize_sensitive_info(&account_name),
            sanitize_sensitive_info(&self.input.name),
            account.exp_date,
            self.offset_secs
        );
        let subject = account_name.to_string();
        let outcome = self
            .provision_renew_or_new(
                ProvisionKind::Alias,
                &subject,
                &acct_selection.clone(),
                (&old_username, &old_password),
            )
            .await;
        match outcome {
            RenewNewOutcome::Renewed => {
                self.provisioned_aliases = self.provisioned_aliases.saturating_add(1);
                self.finish_renewed_alias(idx, &account_name, &acct_selection, (&old_username, &old_password)).await;
            }
            RenewNewOutcome::Created { username: new_username, password: new_password, base_url } => {
                self.create_refreshed_alias(new_username, new_password, base_url).await;
            }
            RenewNewOutcome::Unchanged => {}
        }
    }

    async fn finish_renewed_alias(
        &mut self,
        idx: usize,
        account_name: &Arc<str>,
        acct_selection: &ProxyRoute,
        old: (&str, &str),
    ) {
        let adult_suffix = sanitize_sensitive_info(account_name).into_owned();
        self.apply_adult_content(acct_selection, old, &adult_suffix).await;
        let refreshed_exp =
            self.fetch_client_info_and_record(acct_selection, account_name.as_ref(), old.0, old.1).await.ok().flatten();
        let Some(new_exp) = refreshed_exp else {
            debug_if_enabled!(
                "panel_api boot/update renew/create succeeded but exp_date refresh failed for {}",
                sanitize_sensitive_info(account_name)
            );
            return;
        };
        let target = AccountTarget { name: Arc::clone(account_name), is_root: false };
        let result = self.persist_expiry(&target, old, old, false, new_exp).await;
        match result {
            Ok(()) => {
                if let Some(account) = self.accounts.get_mut(idx) {
                    account.exp_date = Some(new_exp);
                }
            }
            Err(err) => debug_if_enabled!(
                "panel_api boot/update failed to persist exp_date to csv for {}: {}",
                sanitize_sensitive_info(account_name),
                err
            ),
        }
    }

    async fn create_refreshed_alias(
        &mut self,
        new_username: String,
        new_password: String,
        base_url_from_resp: Option<String>,
    ) {
        let base_url = resolve_provisioned_account_base_url(
            self.input.url.as_str(),
            base_url_from_resp.as_deref(),
            &new_username,
            &new_password,
        );
        let alias_name = derive_unique_alias_name_set(&self.existing_names, &self.input.name, &new_username);
        self.existing_names.insert(alias_name.clone().into());
        let adult_suffix = sanitize_sensitive_info(&alias_name).into_owned();
        let input_route = self.input_route.clone();
        self.apply_adult_content(&input_route, (&new_username, &new_password), &adult_suffix).await;
        let exp_date = panel_client_info(
            self.app_state.as_ref(),
            self.panel_cfg,
            &self.input_route,
            new_username.as_str(),
            new_password.as_str(),
            self.time_ctx.as_ref(),
        )
        .await
        .ok()
        .and_then(|info| info.exp_date);
        if let Err(err) = self.append_account(&alias_name, &base_url, &new_username, &new_password, exp_date).await {
            debug_if_enabled!(
                "panel_api boot/update failed to append new csv account for {}: {}",
                sanitize_sensitive_info(&alias_name),
                err
            );
            return;
        }
        self.newly_created_accounts.push(AccountCredentials {
            name: alias_name.into(),
            username: new_username,
            password: new_password,
            exp_date,
        });
        self.provisioned_aliases = self.provisioned_aliases.saturating_add(1);
    }

    async fn adult_sweep(&mut self) {
        if !self.adult_enabled() {
            return;
        }
        for idx in 0..self.accounts.len() {
            let account = self.accounts[idx].clone();
            let Ok(acct_selection) = self.app_state.route_for_account(self.input, Some(account.name.as_ref())) else {
                debug_if_enabled!(
                    "panel_api client_adult_content skipped for {}: no proxy route",
                    sanitize_sensitive_info(&account.name)
                );
                continue;
            };
            let adult_suffix = sanitize_sensitive_info(&account.name).into_owned();
            self.apply_adult_content(&acct_selection, (&account.username, &account.password), &adult_suffix).await;
        }
    }
}

impl BootSync<'_> {
    async fn ensure_pool(&mut self) {
        if let Some(min_pool) = self.min_pool.filter(|min| *min > 0) {
            let root_valid = root_counts_towards_pool(&self.accounts, &self.input.name);
            let alias_min = min_pool.saturating_sub(u16::from(root_valid));
            let (pool_changed, pool_provisioned) = ensure_alias_pool_min(
                self.app_state,
                self.input.as_ref(),
                self.panel_cfg,
                &mut self.accounts,
                alias_min,
                self.csv_path.as_deref(),
                &mut self.patches,
                self.time_ctx.as_ref(),
                self.effective_now,
                self.optional,
            )
            .await;
            if pool_changed {
                if self.csv_path.is_some() {
                    self.any_change = true;
                } else {
                    self.pending_sources_yml = true;
                }
            }
            self.provisioned_aliases = self.provisioned_aliases.saturating_add(pool_provisioned);
        }
        if alias_pool_has_min(self.panel_cfg) {
            let valid_total = count_valid_accounts_at(&self.accounts, self.effective_now);
            debug_if_enabled!(
                "panel_api boot/update provisioning total for input {} (offset={}s): enabled_users={}, valid_accounts={}, provisioned_root={}, provisioned_aliases={}",
                sanitize_sensitive_info(&self.input.name),
                self.offset_secs,
                self.enabled_users,
                valid_total,
                self.provisioned_root,
                self.provisioned_aliases
            );
        }
    }

    async fn remove_expired_phase(&mut self) {
        if !alias_pool_remove_expired(self.panel_cfg) {
            return;
        }
        if let Some(csv_path) = self.csv_path.as_ref() {
            let csv_lock = self.app_state.app_config.file_locks.write_lock(csv_path).await;
            match csv_patch_batch_remove_expired(self.app_state, &csv_lock, self.input.input_type, csv_path).await {
                Ok(true) => self.any_change = true,
                Ok(false) => {}
                Err(err) => debug_if_enabled!("panel_api boot sync failed to remove expired csv accounts: {}", err),
            }
        } else {
            self.patches.push(SourcesYmlPatch::RemoveExpiredAliases { input_name: Arc::clone(&self.input.name) });
            self.pending_sources_yml = true;
        }
    }

    async fn account_info_phase(&mut self) {
        if !self.optional.contains(PanelApiOptionalFlags::AccountInfo) {
            return;
        }
        let creds = self.accounts.first().map(|acct| (acct.username.as_str(), acct.password.as_str()));
        match account_info_route(&self.app_state.proxy_snapshot(), self.input, &self.accounts) {
            Ok(route) => match panel_account_info(self.app_state.as_ref(), self.panel_cfg, &route, creds).await {
                Ok(Some(credits)) => {
                    let normalized = credits.trim().to_string();
                    if !normalized.is_empty() {
                        self.patches.push(SourcesYmlPatch::UpdatePanelApiCredits {
                            input_name: Arc::clone(&self.input.name),
                            credits: normalized,
                        });
                        self.pending_sources_yml = true;
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    debug_if_enabled!(
                        "panel_api account_info failed for {}: {}",
                        sanitize_sensitive_info(&self.input.name),
                        sanitize_sensitive_info(&err.to_string())
                    );
                }
            },
            Err(_) => debug_if_enabled!(
                "panel_api account_info skipped for {}: no proxy route",
                sanitize_sensitive_info(&self.input.name)
            ),
        }
    }

    async fn final_sort_phase(&mut self) {
        if self.panel_cfg.alias_pool.is_none() {
            return;
        }
        if let Some(csv_path) = self.csv_path.as_ref() {
            let csv_lock = self.app_state.app_config.file_locks.write_lock(csv_path).await;
            match csv_patch_batch_sort_by_exp_date(
                self.app_state,
                &csv_lock,
                self.input.input_type,
                csv_path,
                AliasExpDateSortOrder::NewestFirst,
            )
            .await
            {
                Ok(true) => self.any_change = true,
                Ok(false) => {}
                Err(err) => debug_if_enabled!(
                    "panel_api boot/update final sort failed for csv alias pool {}: {}",
                    sanitize_sensitive_info(&self.input.name),
                    err
                ),
            }
        } else if self.pending_sources_yml && !self.source_yml_sort_requested {
            self.patches.push(SourcesYmlPatch::SortAliases {
                input_name: Arc::clone(&self.input.name),
                order: AliasExpDateSortOrder::NewestFirst,
            });
        }
    }

    async fn persist_patches_phase(&mut self) {
        if !self.pending_sources_yml {
            return;
        }
        match execute_account_source_patches(self.app_state, self.sources_path, &self.patches).await {
            Ok(true) => self.any_change = true,
            Ok(false) => {}
            Err(err) => debug_if_enabled!("panel_api boot sync failed to persist source.yml patches: {}", err),
        }
    }
}

pub(super) async fn sync_panel_api_for_input_on_boot(
    app_state: &Arc<AppState>,
    input: &Arc<ConfigInput>,
    sources_path: &Path,
) -> bool {
    let Some(panel_cfg) = input.panel_api.as_ref() else {
        return false;
    };
    if !panel_cfg.enabled || panel_cfg.url.trim().is_empty() {
        return false;
    }
    if let Err(err) = validate_panel_api_config(panel_cfg) {
        debug_if_enabled!(
            "panel_api boot sync skipped for {}: {}",
            sanitize_sensitive_info(&input.name),
            sanitize_sensitive_info(&err.to_string())
        );
        return false;
    }
    let optional = resolve_panel_api_optional_flags(panel_cfg, &input.name);
    let Ok(input_route) = app_state.route_for_account(input, None) else {
        warn!(
            "panel_api sync skipped for {}: the input has no proxy route in the current configuration",
            sanitize_sensitive_info(&input.name)
        );
        return false;
    };
    let _input_lock =
        app_state.app_config.file_locks.write_lock_str(format!("panel_api:{}", input.name).as_str()).await;
    let csv_path = match resolve_batch_alias_path(input.t_batch_url.as_deref()) {
        Ok(path) => path,
        Err(err) => {
            warn!(
                "panel_api boot sync skipped alias mutations for batch input {}: {}",
                sanitize_sensitive_info(&input.name),
                sanitize_sensitive_info(&err.to_string())
            );
            return false;
        }
    };
    let mut accounts = collect_accounts(input.as_ref());
    if panel_cfg.alias_pool.is_some() {
        sort_account_aliases_keep_root_first(&mut accounts, &input.name);
    }
    let existing_names: HashSet<Arc<str>> = accounts.iter().map(|a| a.name.clone()).collect();
    let offset_secs = panel_cfg
        .provisioning
        .offset
        .as_deref()
        .and_then(|v| parse_panel_api_provisioning_offset_secs(v).ok())
        .unwrap_or(0);
    let mut sync = BootSync {
        app_state,
        input,
        panel_cfg,
        input_route,
        sources_path,
        csv_path,
        optional,
        time_ctx: None,
        effective_now: get_current_timestamp(),
        offset_secs,
        min_pool: None,
        enabled_users: 0,
        accounts,
        existing_names,
        newly_created_accounts: Vec::new(),
        patches: Vec::new(),
        pending_sources_yml: false,
        source_yml_sort_requested: false,
        any_change: false,
        provisioned_root: 0,
        provisioned_aliases: 0,
    };
    sync.load_time_context().await;
    sync.refresh_all_expiries().await;
    // Read after the panel calls above, so it counts the users that exist now.
    sync.min_pool = resolve_alias_pool_min(app_state.as_ref(), &sync.input.name, panel_cfg);
    sync.refresh_root().await;
    sync.refresh_aliases().await;
    sync.adult_sweep().await;
    sync.ensure_pool().await;
    sync.remove_expired_phase().await;
    sync.account_info_phase().await;
    sync.final_sort_phase().await;
    sync.persist_patches_phase().await;
    sync.any_change
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acct(name: &str, exp_date: Option<i64>) -> AccountCredentials {
        AccountCredentials {
            name: Arc::from(name),
            username: format!("{name}-user"),
            password: "pass".to_string(),
            exp_date,
        }
    }

    #[test]
    fn root_refresh_decision_covers_expiry_states() {
        let now = 2000;
        let offset = 1000;
        let missing = root_refresh_decision(None, now, offset);
        assert!(missing.should_refresh());
        assert!(!missing.expired && !missing.expiring && !missing.park_old_root());

        let expired = root_refresh_decision(Some(1000), now, offset);
        assert!(expired.expired && expired.should_refresh() && !expired.park_old_root());

        let at_now = root_refresh_decision(Some(2000), now, offset);
        assert!(at_now.expired && !at_now.expiring);

        let expiring = root_refresh_decision(Some(2500), now, offset);
        assert!(expiring.expiring && expiring.should_refresh() && expiring.park_old_root());

        let at_deadline = root_refresh_decision(Some(3000), now, offset);
        assert!(at_deadline.expiring && at_deadline.park_old_root());

        let valid = root_refresh_decision(Some(3001), now, offset);
        assert!(!valid.should_refresh() && !valid.expired && !valid.expiring && !valid.park_old_root());

        let negative = root_refresh_decision(Some(-5), now, offset);
        assert!(negative.expired && negative.expiring && negative.should_refresh() && !negative.park_old_root());
    }

    #[test]
    fn desired_alias_count_follows_pool_rules() {
        assert_eq!(desired_alias_count(None, true, 3), 3);
        assert_eq!(desired_alias_count(None, false, 3), 3);
        assert_eq!(desired_alias_count(Some(0), true, 3), 3);
        assert_eq!(desired_alias_count(Some(2), true, 9), 1);
        assert_eq!(desired_alias_count(Some(2), false, 9), 2);
        assert_eq!(desired_alias_count(Some(1), true, 9), 0);
    }

    #[test]
    fn alias_refresh_plan_filters_sorts_and_caps() {
        let input_name: Arc<str> = Arc::from("in");
        let accounts = vec![
            acct("in", Some(4_102_444_800)),
            acct("a", None),
            acct("b", Some(1000)),
            acct("c", Some(2500)),
            acct("d", Some(4_102_444_800)),
        ];
        let plan = alias_refresh_plan(&accounts, &input_name, 2000, 1000, 2, true);
        assert_eq!(plan.expiring, 1);
        assert_eq!(plan.expired, 1);
        assert_eq!(plan.valid_beyond_offset, 1);
        assert_eq!(plan.refresh, [1]);

        let wide = alias_refresh_plan(&accounts, &input_name, 2000, 1000, 5, true);
        assert_eq!(wide.refresh, [1, 3]);

        let none_needed = alias_refresh_plan(&accounts, &input_name, 2000, 1000, 1, true);
        assert_eq!(none_needed.refresh, [] as [usize; 0]);

        let disabled = alias_refresh_plan(&accounts, &input_name, 2000, 1000, 5, false);
        assert_eq!(disabled.refresh, [] as [usize; 0]);
        assert_eq!(disabled.valid_beyond_offset, 1);
    }

    #[test]
    fn merged_time_context_applies_cache_only_without_root_expiry() {
        let cached = PanelApiTimeCacheEntry {
            expire_mode: PanelApiExpireMode::ServerTzString,
            server_tz: Some("Europe/Berlin".to_string()),
            skew_secs: Some(9),
        };
        let (mode, tz, skew) = merged_time_context(Some(1000), Some("1000"), None, Some(5), Some(&cached));
        assert_eq!(mode, PanelApiExpireMode::UtcString);
        assert_eq!(tz, None);
        assert_eq!(skew, Some(5));

        let (mode, tz, skew) = merged_time_context(None, None, None, None, Some(&cached));
        assert_eq!(mode, PanelApiExpireMode::ServerTzString);
        assert_eq!(tz, Some("Europe/Berlin".parse::<Tz>().expect("tz")));
        assert_eq!(skew, Some(9));

        let (mode, tz, skew) = merged_time_context(None, None, None, Some(7), Some(&cached));
        assert_eq!(mode, PanelApiExpireMode::ServerTzString);
        assert_eq!(tz, Some("Europe/Berlin".parse::<Tz>().expect("tz")));
        assert_eq!(skew, Some(7));

        let (mode, tz, skew) = merged_time_context(None, None, None, None, None);
        assert_eq!(mode, PanelApiExpireMode::UtcString);
        assert_eq!(tz, None);
        assert_eq!(skew, None);
    }

    #[test]
    fn batch_type_for_maps_single_inputs_only() {
        assert_eq!(batch_type_for(InputType::Xtream), InputType::XtreamBatch);
        assert_eq!(batch_type_for(InputType::M3u), InputType::M3uBatch);
        assert_eq!(batch_type_for(InputType::XtreamBatch), InputType::XtreamBatch);
        assert_eq!(batch_type_for(InputType::M3uBatch), InputType::M3uBatch);
        assert_eq!(batch_type_for(InputType::Stalker), InputType::Stalker);
    }
}
