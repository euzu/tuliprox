use crate::{
    api::{
        model::AppState,
        source_yml_patch::{
            apply_runtime_source_patches, merge_runtime_document, runtime_patch_document, SourcesYmlPatch,
        },
    },
    config_loader::auto_write_allowed,
    model::{is_input_expired, ConfigInput},
    repository::{self, AliasExpDateSortOrder},
};
use shared::{
    error::TuliproxError,
    model::{AccountDisableReason, ConfigInputAliasDto, InputType},
};
use std::{future::Future, path::Path, sync::Arc};

/// Synchronizes runtime sources with a CSV mutation. Callers refresh the provider manager afterwards.
fn sync_runtime_csv_accounts(
    app_state: &AppState,
    csv_path: &Path,
    before: &[ConfigInputAliasDto],
    after: &[ConfigInputAliasDto],
    renewed_account: Option<&str>,
) -> Result<(), TuliproxError> {
    loop {
        let current = app_state.app_config.sources.load_full();
        let mut doc = runtime_patch_document(&current);
        for (runtime, input) in current.inputs.iter().zip(&mut doc.inputs) {
            if runtime
                .t_batch_url
                .as_ref()
                .and_then(|url| repository::get_csv_file_path(url).ok())
                .is_none_or(|path| path != csv_path)
            {
                continue;
            }
            let root = before.iter().find(|alias| {
                alias.username == runtime.username && alias.password == runtime.password && alias.url == runtime.url
            });
            let root_name = root.map(|alias| &alias.name);
            if let Some(updated) = root_name.and_then(|name| after.iter().find(|alias| &alias.name == name)) {
                input.url.clone_from(&updated.url);
                input.username.clone_from(&updated.username);
                input.password.clone_from(&updated.password);
                input.exp_date = updated.exp_date;
                input.max_connections = updated.max_connections;
                input.priority = updated.priority;
                let renewed =
                    renewed_account.is_some_and(|name| name == input.name.as_ref() || name == updated.name.as_ref());
                if runtime.is_manually_disabled() {
                    input.account_disabled = true;
                    input.account_disabled_reason = Some(AccountDisableReason::Manual);
                } else {
                    input.account_disabled = !updated.enabled || (runtime.account_disabled && !renewed);
                    input.account_disabled_reason = if !input.account_disabled {
                        None
                    } else if runtime.account_disabled && !renewed {
                        runtime.account_disabled_reason
                    } else {
                        updated.account_disabled_reason
                    };
                }
            } else if root.is_some() {
                input.account_disabled = true;
                input.account_disabled_reason =
                    if runtime.account_disabled { runtime.account_disabled_reason } else { None };
            }
            input.aliases = Some(after.iter().filter(|alias| Some(&alias.name) != root_name).cloned().collect());
            for alias in input.aliases.iter_mut().flatten() {
                if let Some(old) = runtime.aliases.iter().flatten().find(|old| old.name == alias.name) {
                    if old.is_manually_disabled() {
                        alias.enabled = false;
                        alias.account_disabled_reason = Some(AccountDisableReason::Manual);
                    } else if renewed_account != Some(alias.name.as_ref()) && !old.enabled {
                        alias.enabled = false;
                        alias.account_disabled_reason = old.account_disabled_reason;
                    }
                }
                if alias.enabled {
                    alias.account_disabled_reason = None;
                }
            }
        }
        let next = merge_runtime_document(&current, doc)?;
        let previous = app_state.app_config.sources.compare_and_swap(&current, Arc::new(next));
        if Arc::ptr_eq(&previous, &current) {
            if let Some(name) = renewed_account {
                app_state.active_provider.reset_account_health(&Arc::from(name));
            }
            return Ok(());
        }
    }
}

fn backup_dir(app_state: &AppState) -> String { app_state.app_config.config.load().get_backup_dir().into_owned() }

fn parse_csv(input_type: InputType, content: &[u8]) -> Result<Vec<ConfigInputAliasDto>, TuliproxError> {
    repository::csv_read_inputs_from_reader(input_type, std::io::BufReader::new(std::io::Cursor::new(content)))
        .map_err(|err| TuliproxError::ConfigInput(err.to_string()))
}

fn may_write_csv(app_state: &AppState, csv_path: &Path) -> bool {
    auto_write_allowed(&app_state.app_config, csv_path, "provider account changes")
}

fn has_account(input: &ConfigInput, name: &str) -> bool {
    input.name.as_ref() == name || input.aliases.iter().flatten().any(|alias| alias.name.as_ref() == name)
}

/// Applies an account change to the inputs that load `csv_path`, in the running config only.
fn patch_runtime_accounts(
    app_state: &AppState,
    csv_path: &Path,
    renewed_account: Option<&Arc<str>>,
    patches: impl Fn(&ConfigInput) -> Vec<SourcesYmlPatch>,
) -> Result<bool, TuliproxError> {
    let before = app_state.app_config.sources.load_full();
    let patches: Vec<SourcesYmlPatch> = before
        .inputs
        .iter()
        .filter(|input| {
            input.t_batch_url.as_ref().and_then(|url| repository::get_csv_file_path(url).ok()).as_deref()
                == Some(csv_path)
        })
        .filter(|input| renewed_account.is_none_or(|name| has_account(input, name)))
        .flat_map(|input| patches(input))
        .collect();
    if patches.is_empty() {
        return Err(TuliproxError::ConfigInput(format!("No matching account of {} is loaded", csv_path.display())));
    }
    apply_runtime_source_patches(&app_state.app_config, &patches)?;
    if let Some(name) = renewed_account {
        app_state.active_provider.reset_account_health(name);
    }
    app_state.active_provider.update_config(&app_state.app_config);
    Ok(!Arc::ptr_eq(&before, &app_state.app_config.sources.load_full()))
}

/// Runs a repository CSV mutation under the caller's write lock and mirrors the result into the
/// runtime sources. Backups are taken by the repository only when the file actually changes.
async fn mutate_csv<T, F: Future<Output = Result<T, TuliproxError>>>(
    app_state: &AppState,
    _guard: &crate::utils::FileWriteGuard,
    input_type: InputType,
    csv_path: &Path,
    mutation: F,
    renewed_account: Option<&str>,
) -> Result<T, TuliproxError> {
    let original = tokio::fs::read(csv_path).await.map_err(|err| TuliproxError::Io(err.to_string()))?;
    let synchronized =
        app_state.app_config.file_locks.is_internal_revision_hash(csv_path, &blake3::hash(&original)).await;
    let result = mutation.await?;
    let content = tokio::fs::read(csv_path).await.map_err(|err| TuliproxError::Io(err.to_string()))?;
    if original != content || renewed_account.is_some() {
        let before = parse_csv(input_type, &original)?;
        let after = parse_csv(input_type, &content)?;
        sync_runtime_csv_accounts(app_state, csv_path, &before, &after, renewed_account)?;
        app_state.active_provider.update_config(&app_state.app_config);
    }
    if synchronized {
        app_state.app_config.file_locks.mark_internal_write_content(csv_path, &content).await;
    }
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn csv_patch_batch_append(
    app_state: &AppState,
    guard: &crate::utils::FileWriteGuard,
    csv_path: &Path,
    input_type: InputType,
    alias_name: &str,
    base_url: &str,
    username: &str,
    password: &str,
    exp_date: Option<i64>,
) -> Result<(), TuliproxError> {
    if !may_write_csv(app_state, csv_path) {
        let url = if input_type == InputType::M3uBatch {
            let base = url::Url::parse(base_url).map_err(|err| TuliproxError::ConfigInput(err.to_string()))?;
            repository::build_m3u_url(&base, Some(username), Some(password))
                .map_err(|err| TuliproxError::ConfigInput(err.to_string()))?
                .to_string()
        } else {
            base_url.to_string()
        };
        return patch_runtime_accounts(app_state, csv_path, None, |input| {
            vec![SourcesYmlPatch::AddAlias {
                input_name: Arc::clone(&input.name),
                alias_name: Arc::from(alias_name),
                base_url: url.clone(),
                username: username.to_string(),
                password: password.to_string(),
                exp_date,
            }]
        })
        .map(|_| ());
    }
    let backup_dir = backup_dir(app_state);
    mutate_csv(
        app_state,
        guard,
        input_type,
        csv_path,
        repository::csv_patch_batch_append(
            csv_path,
            input_type,
            alias_name,
            base_url,
            username,
            password,
            exp_date,
            &backup_dir,
        ),
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn csv_patch_batch_update_exp_date(
    app_state: &AppState,
    guard: &crate::utils::FileWriteGuard,
    input_type: InputType,
    csv_path: &Path,
    account_name: &Arc<str>,
    username: &str,
    password: &str,
    exp_date: i64,
) -> Result<(), TuliproxError> {
    if !may_write_csv(app_state, csv_path) {
        return patch_runtime_accounts(app_state, csv_path, Some(account_name), |input| {
            vec![SourcesYmlPatch::UpdatePanelAccountExpiry {
                input_name: Arc::clone(&input.name),
                account_name: Arc::clone(account_name),
                exp_date,
            }]
        })
        .map(|_| ());
    }
    let backup_dir = backup_dir(app_state);
    mutate_csv(
        app_state,
        guard,
        input_type,
        csv_path,
        repository::csv_patch_batch_update_exp_date(
            input_type,
            csv_path,
            account_name,
            username,
            password,
            exp_date,
            &backup_dir,
        ),
        Some(account_name.as_ref()),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn csv_patch_batch_update_credentials(
    app_state: &AppState,
    guard: &crate::utils::FileWriteGuard,
    input_type: InputType,
    csv_path: &Path,
    account_name: &Arc<str>,
    old_username: &str,
    old_password: &str,
    new_username: &str,
    new_password: &str,
    exp_date: Option<i64>,
) -> Result<(), TuliproxError> {
    if !may_write_csv(app_state, csv_path) {
        return patch_runtime_accounts(app_state, csv_path, Some(account_name), |input| {
            let (username, password) = (new_username.to_string(), new_password.to_string());
            vec![if input.name == *account_name {
                SourcesYmlPatch::UpdateRootCredentials {
                    input_name: Arc::clone(&input.name),
                    username,
                    password,
                    exp_date,
                }
            } else {
                SourcesYmlPatch::UpdateAliasCredentials {
                    input_name: Arc::clone(&input.name),
                    alias_name: Arc::clone(account_name),
                    username,
                    password,
                    exp_date,
                }
            }]
        })
        .map(|_| ());
    }
    let backup_dir = backup_dir(app_state);
    mutate_csv(
        app_state,
        guard,
        input_type,
        csv_path,
        repository::csv_patch_batch_update_credentials(
            input_type,
            csv_path,
            account_name,
            old_username,
            old_password,
            new_username,
            new_password,
            exp_date,
            &backup_dir,
        ),
        Some(account_name.as_ref()),
    )
    .await
}

pub(crate) async fn csv_patch_batch_update_account_states(
    app_state: &AppState,
    guard: &crate::utils::FileWriteGuard,
    input_type: InputType,
    csv_path: &Path,
    updates: &[repository::BatchAccountStateUpdate],
) -> Result<repository::CsvAccountPatchResult, TuliproxError> {
    let backup_dir = backup_dir(app_state);
    mutate_csv(
        app_state,
        guard,
        input_type,
        csv_path,
        repository::csv_patch_batch_update_account_states(input_type, csv_path, updates, &backup_dir),
        None,
    )
    .await
}

pub(crate) async fn csv_patch_batch_remove_expired(
    app_state: &AppState,
    guard: &crate::utils::FileWriteGuard,
    input_type: InputType,
    csv_path: &Path,
) -> Result<bool, TuliproxError> {
    if !may_write_csv(app_state, csv_path) {
        return patch_runtime_accounts(app_state, csv_path, None, |input| {
            let mut patches = vec![SourcesYmlPatch::RemoveExpiredAliases { input_name: Arc::clone(&input.name) }];
            // The root account cannot be removed, so an expired one is taken out of use.
            if is_input_expired(input.exp_date) {
                patches.push(SourcesYmlPatch::SetAccountDisabled {
                    input_name: Arc::clone(&input.name),
                    account_name: Arc::clone(&input.name),
                });
            }
            patches
        });
    }
    let backup_dir = backup_dir(app_state);
    let mutation = repository::csv_patch_batch_remove_expired(input_type, csv_path, &backup_dir);
    mutate_csv(app_state, guard, input_type, csv_path, mutation, None).await
}

pub(crate) async fn csv_patch_batch_sort_by_exp_date(
    app_state: &AppState,
    guard: &crate::utils::FileWriteGuard,
    input_type: InputType,
    csv_path: &Path,
    order: AliasExpDateSortOrder,
) -> Result<bool, TuliproxError> {
    if !may_write_csv(app_state, csv_path) {
        return patch_runtime_accounts(app_state, csv_path, None, |input| {
            vec![SourcesYmlPatch::SortAliases { input_name: Arc::clone(&input.name), order }]
        });
    }
    let backup_dir = backup_dir(app_state);
    let mutation = repository::csv_patch_batch_sort_by_exp_date(input_type, csv_path, order, &backup_dir);
    mutate_csv(app_state, guard, input_type, csv_path, mutation, None).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_csv_expands_env_after_the_field_split() {
        std::env::set_var("TULIPROX_TEST_CSV4_PASS_6A8E", "p\"w;q");
        let content = "#name;username;password;url\n#!quoted-fields\nacct;user;\"${env:TULIPROX_TEST_CSV4_PASS_6A8E}\";http://p.example:8080\n";
        let aliases = parse_csv(InputType::XtreamBatch, content.as_bytes()).expect("marked batch parses");
        assert_eq!(aliases.len(), 1);
        assert_eq!(aliases[0].password.as_deref(), Some("p\"w;q"));
        assert_eq!(aliases[0].url, "http://p.example:8080");
        std::env::remove_var("TULIPROX_TEST_CSV4_PASS_6A8E");
    }

    #[tokio::test]
    async fn csv_sync_auto_disable_of_enabled_root_drops_stale_manual_reason() {
        use crate::{
            api::api_utils::tests::group_playback_support::GroupPlaybackEnv,
            model::{ConfigInput, SourcesConfig},
        };

        let env = GroupPlaybackEnv::builder(&["solis"]).build().await;
        let csv_path = std::path::PathBuf::from("/tmp/tuliprox-internal-csv-test/aliases.csv");
        let batch_url = format!("batch://{}", csv_path.display());
        let runtime = ConfigInput {
            id: 1,
            name: Arc::from("provider"),
            input_type: InputType::XtreamBatch,
            url: "http://p.example:8080".to_string(),
            username: Some("user".to_string()),
            password: Some("pass".to_string()),
            enabled: true,
            account_disabled: false,
            account_disabled_reason: Some(AccountDisableReason::Manual),
            t_batch_url: Some(batch_url),
            ..ConfigInput::default()
        };
        env.app_state
            .app_config
            .sources
            .store(Arc::new(SourcesConfig { inputs: vec![Arc::new(runtime.clone())], ..SourcesConfig::default() }));
        let alias = |enabled: bool, reason: Option<AccountDisableReason>| ConfigInputAliasDto {
            id: 7,
            name: Arc::from("acct"),
            url: "http://p.example:8080".to_string(),
            username: Some("user".to_string()),
            password: Some("pass".to_string()),
            enabled,
            account_disabled_reason: reason,
            ..ConfigInputAliasDto::default()
        };
        sync_runtime_csv_accounts(
            &env.app_state,
            &csv_path,
            std::slice::from_ref(&alias(true, None)),
            std::slice::from_ref(&alias(false, None)),
            None,
        )
        .expect("csv sync");
        let next = env.app_state.app_config.sources.load_full();
        assert!(next.inputs[0].account_disabled);
        assert_eq!(next.inputs[0].account_disabled_reason, None);

        // A manual exclusion written to the CSV row itself survives the sync.
        let runtime = ConfigInput { account_disabled_reason: Some(AccountDisableReason::Auto), ..runtime };
        env.app_state
            .app_config
            .sources
            .store(Arc::new(SourcesConfig { inputs: vec![Arc::new(runtime)], ..SourcesConfig::default() }));
        sync_runtime_csv_accounts(
            &env.app_state,
            &csv_path,
            std::slice::from_ref(&alias(true, None)),
            std::slice::from_ref(&alias(false, Some(AccountDisableReason::Manual))),
            None,
        )
        .expect("csv sync");
        let next = env.app_state.app_config.sources.load_full();
        assert!(next.inputs[0].account_disabled);
        assert_eq!(next.inputs[0].account_disabled_reason, Some(AccountDisableReason::Manual));
    }
}
