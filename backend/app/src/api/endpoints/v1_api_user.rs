use crate::{
    api::{
        auth_middleware::permission_layer,
        model::AppState,
        panel_api::{sync_panel_api_alias_pool_for_target, target_has_alias_pool_min},
    },
    config_loader::save_api_users,
    model::{ApiProxyConfig, ProxyUserCredentials, TargetUser},
};
use axum::{response::IntoResponse, Router};
use log::error;
use serde_json::json;
use shared::{
    model::{permission::Permission, EventMessage, ProxyUserCredentialsDto, UserLifecycleEvent, UserLifecycleState},
    utils::mask_credentials,
};
use std::{path::Path, sync::Arc};

/// A fresh stable music id for a newly created account: 128 random
/// bits as lowercase hex.
fn generate_music_id() -> String { tuliprox_core::model::generate_music_id() }

struct UserMoveCleanupGuards {
    progress_path: std::path::PathBuf,
    favourites_path: std::path::PathBuf,
    _progress_guard: tuliprox_core::utils::FileWriteGuard,
    _favourites_guard: tuliprox_core::utils::FileWriteGuard,
}

async fn acquire_user_move_guards(
    app_state: &AppState,
    config_path: &str,
    username: &str,
) -> Result<UserMoveCleanupGuards, String> {
    let progress_path =
        tuliprox_repository::watch_progress_repository::watch_progress_path(Path::new(config_path), username)
            .map_err(|err| err.to_string())?;
    let progress_guard = app_state.app_config.file_locks.write_lock(&progress_path).await;
    let favourites_path =
        tuliprox_repository::player_favourites_repository::favourites_path(Path::new(config_path), username)
            .map_err(|err| err.to_string())?;
    let favourites_guard = app_state.app_config.file_locks.write_lock(&favourites_path).await;
    Ok(UserMoveCleanupGuards {
        progress_path,
        favourites_path,
        _progress_guard: progress_guard,
        _favourites_guard: favourites_guard,
    })
}

struct UserStoreCleanupGuards {
    _settings: tuliprox_core::utils::FileWriteGuard,
    _progress: tuliprox_core::utils::FileWriteGuard,
    _favourites: tuliprox_core::utils::FileWriteGuard,
    _teams: tuliprox_core::utils::FileWriteGuard,
}

/// Clears the per-user files of a deleted account under their write locks, in
/// the lock order of the delete flow. The returned guards are held by the
/// caller until the new account is published.
async fn clear_new_user_leftovers(
    app_state: &AppState,
    config_path: &str,
    username: &str,
) -> Result<UserStoreCleanupGuards, String> {
    let base = Path::new(config_path);
    let owner = tuliprox_repository::user_settings_repository::SettingsOwner::authenticated(
        &shared::model::UserId::api(username),
        username,
    )
    .map_err(|err| format!("settings: {err}"))?;
    let settings_path = tuliprox_repository::user_settings_repository::settings_path(base, &owner)
        .map_err(|err| format!("settings: {err}"))?;
    let settings_guard = app_state.app_config.file_locks.write_lock(&settings_path).await;
    let progress_path = tuliprox_repository::watch_progress_repository::watch_progress_path(base, username)
        .map_err(|err| format!("watch progress: {err}"))?;
    let progress_guard = app_state.app_config.file_locks.write_lock(&progress_path).await;
    let favourites_path = tuliprox_repository::player_favourites_repository::favourites_path(base, username)
        .map_err(|err| format!("favourites: {err}"))?;
    let favourites_guard = app_state.app_config.file_locks.write_lock(&favourites_path).await;
    let teams_path = tuliprox_repository::player_teams_repository::teams_path(base, username)
        .map_err(|err| format!("favourite teams: {err}"))?;
    let teams_guard = app_state.app_config.file_locks.write_lock(&teams_path).await;

    let mut errors = Vec::new();
    if let Err(err) =
        tuliprox_repository::user_settings_repository::remove_settings_unlocked(&settings_path, &owner).await
    {
        errors.push(format!("settings: {err}"));
    }
    if let Err(err) = tuliprox_repository::watch_progress_repository::remove_progress_unlocked(&progress_path).await {
        errors.push(format!("watch progress: {err}"));
    }
    if let Err(err) =
        tuliprox_repository::player_favourites_repository::remove_favourites_unlocked(&favourites_path).await
    {
        errors.push(format!("favourites: {err}"));
    }
    if let Err(err) = tuliprox_repository::player_teams_repository::remove_teams_unlocked(&teams_path).await {
        errors.push(format!("favourite teams: {err}"));
    }
    if errors.is_empty() {
        Ok(UserStoreCleanupGuards {
            _settings: settings_guard,
            _progress: progress_guard,
            _favourites: favourites_guard,
            _teams: teams_guard,
        })
    } else {
        Err(format!("Cannot clear leftover data of deleted user {username}: {}", errors.join("; ")))
    }
}

async fn clear_user_target_state_on_move(app_state: &AppState, guards: UserMoveCleanupGuards) -> Result<(), String> {
    tuliprox_repository::watch_progress_repository::remove_target_progress_unlocked(
        &guards.progress_path,
        &app_state.app_config.file_locks,
    )
    .await
    .map_err(|err| err.to_string())?;
    tuliprox_repository::player_favourites_repository::remove_favourites_unlocked(&guards.favourites_path)
        .await
        .map_err(|err| err.to_string())?;
    Ok(())
}

async fn validate_user_filter(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    axum::extract::Json(filter): axum::extract::Json<Option<String>>,
) -> axum::response::Response {
    let api_proxy = app_state.app_config.api_proxy.load();
    let templates = api_proxy.as_ref().and_then(|config| config.templates.as_deref());
    let valid = filter
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .is_none_or(|raw| shared::foundation::get_filter(raw, templates).is_ok());
    if valid {
        axum::http::StatusCode::NO_CONTENT.into_response()
    } else {
        // Parser errors can contain expanded template values that the caller cannot read.
        (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": "Invalid user filter"}))).into_response()
    }
}

#[allow(clippy::too_many_lines)]
async fn save_config_api_proxy_user(
    method: axum::http::Method,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(target_name): axum::extract::Path<String>,
    axum::extract::Json(mut credential): axum::extract::Json<ProxyUserCredentialsDto>,
) -> impl axum::response::IntoResponse + Send {
    let paths = app_state.app_config.paths.load_full();
    let _lock = app_state.app_config.file_locks.write_lock(Path::new(&paths.api_proxy_file_path)).await;

    let runtime_api_proxy = app_state.app_config.api_proxy.load_full();
    let templates = runtime_api_proxy.as_ref().and_then(|config| config.templates.as_deref());
    if let Err(err) = credential.prepare_with_templates(templates) {
        return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()}))).into_response();
    }
    if let Err(err) = credential.validate() {
        return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()}))).into_response();
    }

    let is_update = method == axum::http::Method::PUT;

    // "." and ".." collapse in URL paths, so the scrobbling routes could
    // never address a new user with one of those names. Existing
    // accounts from a config file stay editable through PUT.
    if !is_update && matches!(credential.username.as_str(), "." | "..") {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(json!({
                "error": format!("Username '{}' is not allowed", credential.username)
            })),
        )
            .into_response();
    }

    let mut api_proxy = if let Some(old) = app_state.app_config.api_proxy.load().clone() {
        (*old).clone()
    } else {
        ApiProxyConfig::default()
    };

    if let Some(plan) = credential.plan.as_ref() {
        if !api_proxy.plans.iter().any(|p| p.name == *plan) {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                axum::Json(json!({"error": format!("Unknown user plan {plan}")})),
            )
                .into_response();
        }
    }
    // Apply plan expiry and status on user creation when the user does not supply them.
    if !is_update {
        if let Some(plan) = credential.plan.as_ref().and_then(|name| api_proxy.plans.iter().find(|p| p.name == *name)) {
            if credential.exp_date.is_none() {
                if let Some(expires) =
                    plan.t_expiry_duration.and_then(|duration| duration.expiry_from(chrono::Utc::now().timestamp()))
                {
                    credential.exp_date = Some(expires);
                }
            }
            if credential.status.is_none() {
                if let Some(status) = plan.status {
                    credential.status = Some(status);
                }
            }
        }
    }
    // The stable music id keys the account music state. A create
    // always gets a freshly generated id, ignoring any request
    // value, so delete plus recreate with the same name starts
    // empty even when a removed account's file survived on disk.
    // An update keeps the stored id and ignores the request value,
    // so an edit can never move the account onto another account's
    // state or orphan its own. An update of an account that has no
    // id yet (hand-written config) assigns a fresh one, so saving
    // the account once restores its music access without a restart.
    credential.music_id = if is_update {
        Some(
            api_proxy
                .user
                .iter()
                .flat_map(|target| target.credentials.iter())
                .find(|user| user.username == credential.username)
                .and_then(|user| user.normalized_music_id())
                .unwrap_or_else(generate_music_id),
        )
    } else {
        Some(generate_music_id())
    };
    let new_user = {
        let mut user = ProxyUserCredentials::from(&credential);
        user.resolve_plan_with_templates(&api_proxy.plan_map(), api_proxy.templates.as_deref());
        Arc::new(user)
    };

    // ---------- Search for existing Target and existing User ----------
    let mut existing_target_index: Option<usize> = None; // index of target (target_name), if present
    let mut existing_user_target_index: Option<usize> = None; // index of existing users target
    let mut existing_user_index: Option<usize> = None; // index of the user in the targets credentials list

    for (t_idx, target_user) in api_proxy.user.iter().enumerate() {
        if target_user.target == target_name {
            existing_target_index = Some(t_idx);
        }
        for (u_idx, user) in target_user.credentials.iter().enumerate() {
            if let (Some(u), Some(c)) = (&user.token, &credential.token) {
                if u == c && user.username != credential.username {
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        axum::Json(json!({"error": format!("Duplicate token {}", mask_credentials(c))})),
                    )
                        .into_response();
                }
            }
            if user.username == credential.username {
                // if not an update und username exists -> Error (duplicate username)
                if !is_update {
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        axum::Json(json!({"error": format!("Duplicate username {}", &credential.username)})),
                    )
                        .into_response();
                }

                // mark position of user (for update / move)
                existing_user_target_index = Some(t_idx);
                existing_user_index = Some(u_idx);
            }
        }
    }

    let existing_user_position = if is_update {
        let (Some(user_idx), Some(user_target_idx)) = (existing_user_index, existing_user_target_index) else {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                axum::Json(json!({"error": format!("User {} not found", credential.username)})),
            )
                .into_response();
        };
        Some((user_idx, user_target_idx))
    } else {
        None
    };

    // ---------- create target if new target does not exist ----------
    let target_idx = if let Some(idx) = existing_target_index {
        idx
    } else {
        api_proxy.user.push(TargetUser { target: target_name.clone(), credentials: vec![] });
        api_proxy.user.len() - 1
    };

    let mut target_changed = false;
    if let Some((user_idx, user_target_idx)) = existing_user_position {
        let mut remove_empty_target = false;

        if user_target_idx == target_idx {
            // Update
            api_proxy.user[user_target_idx].credentials[user_idx] = Arc::clone(&new_user);
        } else {
            // Move: remove from old target and insert into new target
            target_changed = true;
            api_proxy.user[user_target_idx].credentials.remove(user_idx);
            api_proxy.user[target_idx].credentials.push(Arc::clone(&new_user));
            remove_empty_target = api_proxy.user[user_target_idx].credentials.is_empty();
        }

        if remove_empty_target {
            api_proxy.user.retain(|t| !t.credentials.is_empty());
        }
    } else {
        // new user
        api_proxy.user[target_idx].credentials.push(Arc::clone(&new_user));
    }

    let new_api_proxy = Arc::new(api_proxy);

    // Validate before anything is persisted: a rejected candidate
    // leaves the file, the user DB and the live config untouched.
    if let Err(err) = app_state.app_config.validate_api_proxy_candidate(&new_api_proxy) {
        return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()}))).into_response();
    }

    let move_guards = if target_changed {
        match acquire_user_move_guards(&app_state, &paths.config_path, new_user.username.as_str()).await {
            Ok(guards) => Some(guards),
            Err(err) => {
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err})))
                    .into_response();
            }
        }
    } else {
        None
    };

    // A deleted user's files can survive a failed removal on delete. A new
    // account must not inherit them: clear the leftovers first and refuse the
    // create when a file cannot be cleared. The guards stay held to the end
    // of the handler, so no writer can refill a cleared file before publish.
    let _leftover_guards = if is_update {
        None
    } else {
        match clear_new_user_leftovers(&app_state, &paths.config_path, new_user.username.as_str()).await {
            Ok(guards) => Some(guards),
            Err(err) => {
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err})))
                    .into_response();
            }
        }
    };

    if let Err(err) = save_api_users(&app_state.app_config, &new_api_proxy).await {
        error!("Failed to save user {}: {err}", new_user.username);
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
            .into_response();
    }

    // Update state after successful save
    if let Err(err) = app_state.app_config.set_api_proxy((*new_api_proxy).clone()) {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
            .into_response();
    }
    if let Some(guards) = move_guards {
        // The user is saved and live already, so the steps below must still run.
        if let Err(err) = clear_user_target_state_on_move(&app_state, guards).await {
            error!("Cannot clear favourites and positions of the old target of {}: {err}", new_user.username);
        }
    }
    // Point the music state store at the published accounts. State
    // files of accounts that are not published stay on disk.
    app_state.subsonic_users.sync_accounts(&new_api_proxy);
    crate::api::api_utils::sync_tp_bindings_with_config(&app_state).await;
    if !is_update {
        // A request of a deleted user with the same name may have bound an
        // id after the delete; the new user starts without it.
        app_state.active_users.clear_user_tp_bindings(new_user.username.as_str()).await;
        app_state.active_users.clear_user_manual_switch_preferences(new_user.username.as_str()).await;
    }
    // Only after the write succeeded and the new config is live: an event
    // published before the store could describe a state no reader can see.
    app_state.event_manager.send_event(EventMessage::UserLifecycle(UserLifecycleEvent::new(
        new_user.username.as_str().into(),
        target_name.as_str().into(),
        if is_update { UserLifecycleState::Updated } else { UserLifecycleState::Created },
    )));

    if target_has_alias_pool_min(&app_state, &target_name) {
        let app_state_clone = Arc::clone(&app_state);
        let target_name_clone = target_name.clone();
        tokio::spawn(async move {
            sync_panel_api_alias_pool_for_target(&app_state_clone, &target_name_clone).await;
        });
    }

    axum::http::StatusCode::OK.into_response()
}

#[allow(clippy::too_many_lines)]
async fn delete_config_api_proxy_user(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path((target_name, username)): axum::extract::Path<(String, String)>,
) -> impl axum::response::IntoResponse + Send {
    let paths = app_state.app_config.paths.load_full();
    let _config_guard = app_state.app_config.file_locks.write_lock(Path::new(&paths.api_proxy_file_path)).await;
    let settings_owner = match tuliprox_repository::user_settings_repository::SettingsOwner::authenticated(
        &shared::model::UserId::api(&username),
        &username,
    ) {
        Ok(owner) => owner,
        Err(err) => {
            return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()}))).into_response()
        }
    };
    let settings_path = match tuliprox_repository::user_settings_repository::settings_path(
        Path::new(&paths.config_path),
        &settings_owner,
    ) {
        Ok(path) => path,
        Err(err) => {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
                .into_response()
        }
    };
    let _settings_guard = app_state.app_config.file_locks.write_lock(&settings_path).await;
    let progress_path = match tuliprox_repository::watch_progress_repository::watch_progress_path(
        Path::new(&paths.config_path),
        &username,
    ) {
        Ok(path) => path,
        Err(err) => {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
                .into_response()
        }
    };
    let _progress_guard = app_state.app_config.file_locks.write_lock(&progress_path).await;
    let favourites_path = match tuliprox_repository::player_favourites_repository::favourites_path(
        Path::new(&paths.config_path),
        &username,
    ) {
        Ok(path) => path,
        Err(err) => {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
                .into_response()
        }
    };
    let _favourites_guard = app_state.app_config.file_locks.write_lock(&favourites_path).await;
    let teams_path =
        match tuliprox_repository::player_teams_repository::teams_path(Path::new(&paths.config_path), &username) {
            Ok(path) => path,
            Err(err) => {
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
                    .into_response()
            }
        };
    let _teams_guard = app_state.app_config.file_locks.write_lock(&teams_path).await;
    if let Some(old_api_proxy) = app_state.app_config.api_proxy.load().clone() {
        let mut api_proxy = (*old_api_proxy).clone();
        let mut modified = false;

        let mut deleted_music_key: Option<String> = None;
        for target_user in &mut api_proxy.user {
            if target_user.target == target_name {
                deleted_music_key = target_user
                    .credentials
                    .iter()
                    .find(|user| user.username == username)
                    .and_then(|user| user.music_state_key());
                let count = target_user.credentials.len();
                target_user.credentials.retain(|user| user.username != username);
                modified = count != target_user.credentials.len();
                break;
            }
        }
        if modified {
            let new_api_proxy = Arc::new(api_proxy);
            // Validate before persistence: a delete that breaks a
            // target reference answers 400 and leaves the account
            // and its music state untouched.
            if let Err(err) = app_state.app_config.validate_api_proxy_candidate(&new_api_proxy) {
                return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()})))
                    .into_response();
            }
            if let Err(err) = save_api_users(&app_state.app_config, &new_api_proxy).await {
                error!("Failed to delete user {username}: {err}");
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
                    .into_response();
            }
            // The candidate passed validation above, so the publish
            // cannot fail on the same checks. A delete only removes
            // users and cannot add a collision.
            if let Err(err) = app_state.app_config.set_api_proxy((*new_api_proxy).clone()) {
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
                    .into_response();
            }
            // Published: the account removal is committed. Syncing
            // drops the deleted account from the music state store
            // (late writes for its key fail closed), then its state
            // file and sidecars are deleted explicitly after its
            // in-flight flush drained, scrobbling credentials
            // included. The deletion is best effort and never fails
            // the delete, and a successful delete does not guarantee
            // the file is gone. When another account in the committed
            // candidate still carries the same key (a duplicate-id
            // repair), the file belongs to the survivor and stays.
            // A password change does not reach this path and keeps
            // the state.
            app_state.subsonic_users.sync_accounts(&new_api_proxy);
            // The deleted username leaves its header bindings behind unless
            // they go here; a recreated user must not inherit them.
            app_state.active_users.clear_user_tp_bindings(&username).await;
            app_state.active_users.clear_user_manual_switch_preferences(&username).await;
            if let Some(key) = &deleted_music_key {
                let still_used = new_api_proxy
                    .user
                    .iter()
                    .flat_map(|target_user| target_user.credentials.iter())
                    .any(|user| user.music_state_key().as_deref() == Some(key.as_str()));
                if !still_used {
                    app_state.subsonic_users.delete_state_for_key(key).await;
                }
            }
            // The account removal is committed, so every cleanup step must run even
            // when an earlier one fails. Errors are collected and reported at the end.
            let mut cleanup_errors: Vec<String> = Vec::new();
            if let Err(err) =
                tuliprox_repository::user_settings_repository::remove_settings_unlocked(&settings_path, &settings_owner)
                    .await
            {
                error!("Failed to delete settings of user {username}: {err}");
                cleanup_errors.push(format!("settings: {err}"));
            }
            if let Err(err) =
                tuliprox_repository::watch_progress_repository::remove_progress_unlocked(&progress_path).await
            {
                error!("Failed to delete watch progress of user {username}: {err}");
                cleanup_errors.push(format!("watch progress: {err}"));
            }
            if let Err(err) =
                tuliprox_repository::player_favourites_repository::remove_favourites_unlocked(&favourites_path).await
            {
                error!("Failed to delete favourites of user {username}: {err}");
                cleanup_errors.push(format!("favourites: {err}"));
            }
            if let Err(err) = tuliprox_repository::player_teams_repository::remove_teams_unlocked(&teams_path).await {
                error!("Failed to delete favourite teams of user {username}: {err}");
                cleanup_errors.push(format!("favourite teams: {err}"));
            }
            // The category order files live in the user storage directory, which the
            // delete flow otherwise leaves behind; a recreated user must not inherit them.
            if let Err(err) = tuliprox_repository::delete_user_category_orders(&app_state.app_config, &username).await {
                error!("Failed to delete category orders of user {username}: {err}");
                cleanup_errors.push(format!("category orders: {err}"));
            }

            let config = app_state.app_config.config.load();
            let rule_repo =
                tuliprox_repository::recording_rule_repository::RecordingRuleRepository::new(&config.storage_dir);
            let owner_id = shared::model::UserId::api(&username);
            match rule_repo.delete_by_owner(&owner_id).await {
                Ok(removed) => {
                    if removed > 0 {
                        let _ = app_state.event_manager.send_event(EventMessage::RecordingRulesChanged);
                    }
                }
                Err(err) => {
                    error!("Failed to delete recording rules of user {username}: {err}");
                    cleanup_errors.push(format!("recording rules: {err}"));
                }
            }

            app_state.event_manager.send_event(EventMessage::UserLifecycle(UserLifecycleEvent::new(
                username.as_str().into(),
                target_name.as_str().into(),
                UserLifecycleState::Deleted,
            )));
            if !cleanup_errors.is_empty() {
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(json!({"error": cleanup_errors.join("; ")})),
                )
                    .into_response();
            }
        } else {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                axum::Json(json!({"error": format!("User not found {username} in target {target_name}")})),
            )
                .into_response();
        }
    }
    axum::http::StatusCode::OK.into_response()
}

/// Terminates a specific playback session for a user.
///
/// This is the explicit `Terminate` path from the playback state machine:
/// - Removes the session and all associated streams
/// - Releases the counted lease if held
/// - Sets lifecycle to `Expired`
pub(in crate::api) async fn terminate_user_session(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path((username, session_token)): axum::extract::Path<(String, String)>,
) -> impl axum::response::IntoResponse {
    crate::api::api_utils::terminate_session_token(&app_state, &username, &session_token).await;
    (axum::http::StatusCode::NO_CONTENT).into_response()
}

pub fn v1_api_user_register(router: Router<Arc<AppState>>) -> axum::Router<Arc<AppState>> {
    router
        .route("/user/filter/validate", axum::routing::post(validate_user_filter))
        .route("/user/{target}", axum::routing::post(save_config_api_proxy_user))
        .route("/user/{target}", axum::routing::put(save_config_api_proxy_user))
        .route("/user/{target}/{username}", axum::routing::delete(delete_config_api_proxy_user))
        .route("/user/{username}/session/{session_token}", axum::routing::delete(terminate_user_session))
}

pub fn v1_api_user_register_with_permissions(
    router: Router<Arc<AppState>>,
    app_state: &Arc<AppState>,
) -> axum::Router<Arc<AppState>> {
    let user_write_routes = Router::new()
        .route("/filter/validate", axum::routing::post(validate_user_filter))
        .route("/{target}", axum::routing::post(save_config_api_proxy_user).put(save_config_api_proxy_user))
        .route("/{target}/{username}", axum::routing::delete(delete_config_api_proxy_user))
        .route("/{username}/session/{session_token}", axum::routing::delete(terminate_user_session))
        .layer(permission_layer!(app_state, Permission::UserWrite));

    router.nest("/user", user_write_routes)
}

#[cfg(test)]
mod tests {
    use super::v1_api_user_register_with_permissions;
    use crate::{
        api::model::create_test_app_state,
        auth::create_jwt_web_user,
        model::{ApiProxyConfig, Config},
    };
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
        Router,
    };
    use shared::model::{PatternTemplate, Permission, TemplateValue, UserId, WebAuthConfigDto, WebUiConfigDto};
    use std::sync::Arc;
    use tower::ServiceExt;

    #[tokio::test]
    async fn user_filter_validation_requires_user_write_and_keeps_templates_private(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let web_ui = WebUiConfigDto {
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "filter-test".to_owned(),
                secret: "filter-test-secret".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config { web_ui: Some((&web_ui).into()), ..Default::default() };
        let Some(web_auth) = config.web_ui.as_ref().and_then(|web_ui| web_ui.auth.as_ref()) else {
            return Err("missing web auth".into());
        };
        let writer =
            create_jwt_web_user(web_auth, "writer", Permission::UserWrite.into(), 0, UserId::from("web:writer"))?;
        let reader =
            create_jwt_web_user(web_auth, "reader", Permission::UserRead.into(), 0, UserId::from("web:reader"))?;
        let app_state = create_test_app_state(config);
        let mut groups = PatternTemplate {
            name: "groups".to_owned(),
            value: TemplateValue::Single("Sports".to_owned()),
            placeholder: String::new(),
        };
        groups.prepare();
        let mut secret = PatternTemplate {
            name: "invalid_regex".to_owned(),
            value: TemplateValue::Single("private-template-value[".to_owned()),
            placeholder: String::new(),
        };
        secret.prepare();
        app_state.app_config.api_proxy.store(Some(Arc::new(ApiProxyConfig {
            templates: Some(Arc::from([groups, secret])),
            ..Default::default()
        })));
        let router = v1_api_user_register_with_permissions(Router::new(), &app_state).with_state(app_state);
        for (filter, status) in [
            (Some(r#"Group = "!groups!""#), StatusCode::NO_CONTENT),
            (None, StatusCode::NO_CONTENT),
            (Some("  "), StatusCode::NO_CONTENT),
            (Some("("), StatusCode::BAD_REQUEST),
            (Some(r#"Group = "!missing!""#), StatusCode::BAD_REQUEST),
            (Some(r#"Group ~ "!invalid_regex!""#), StatusCode::BAD_REQUEST),
        ] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/user/filter/validate")
                        .header("Authorization", format!("Bearer {writer}"))
                        .header("Content-Type", "application/json")
                        .body(Body::from(serde_json::to_string(&filter)?))?,
                )
                .await?;
            assert_eq!(response.status(), status);
            let body = to_bytes(response.into_body(), 1024).await?;
            if status == StatusCode::NO_CONTENT {
                assert!(body.is_empty());
            } else {
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&body)?,
                    serde_json::json!({"error": "Invalid user filter"})
                );
            }
        }
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/user/filter/validate")
                    .header("Authorization", format!("Bearer {reader}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from("null"))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/user/filter/validate")
                    .header("Content-Type", "application/json")
                    .body(Body::from("null"))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        Ok(())
    }

    fn seed_lastfm_pending(app_state: &Arc<crate::api::model::AppState>, key: &str, username: &str, token: &str) {
        app_state.subsonic_users.store_lastfm_pending(
            token.to_string(),
            key.to_string(),
            username.to_string(),
            i64::MAX / 4,
            1,
            app_state.subsonic_users.epoch(key),
        );
    }

    async fn seed_bob_subsonic_state_and_change_password(
        app_state: &Arc<crate::api::model::AppState>,
        storage_root: &std::path::Path,
        writer: &str,
    ) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
        // Seed Subsonic state with scrobbling credentials for bob.
        app_state.subsonic_users.seed_accounts_for_test(&[("bob", Some("bob-id"))]);
        app_state
            .subsonic_users
            .update("music:bob-id", |data| {
                data.set_starred("song-1".to_string(), 100);
                data.set_listenbrainz_token(Some("lb-bob".to_string()));
                data.set_lastfm(Some(crate::api::model::LastFmSessionData {
                    session_key: "lf-bob".to_string(),
                    username: "lfbob".to_string(),
                }));
                Ok(())
            })
            .await?;
        app_state.subsonic_users.flush_user("music:bob-id").await?;
        let stem = hex::encode(blake3::hash(b"music:bob-id").as_bytes());
        let subsonic_path = storage_root.join("subsonic").join("users").join(format!("{stem}.db"));
        assert!(subsonic_path.exists(), "subsonic state file written");

        // A password change keeps the state.
        let updated = shared::model::ProxyUserCredentialsDto {
            username: "bob".to_string(),
            password: "newpass".to_string(),
            ui_enabled: true,
            ..Default::default()
        };
        let router = v1_api_user_register_with_permissions(Router::new(), app_state).with_state(app_state.clone());
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/user/main")
                    .header("Authorization", format!("Bearer {writer}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from(serde_json::to_string(&updated)?))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let kept = app_state.subsonic_users.snapshot("music:bob-id").await?;
        assert_eq!(kept.starred.get("song-1"), Some(&100), "password change keeps stars");
        assert_eq!(kept.listenbrainz_token.as_deref(), Some("lb-bob"));

        Ok(subsonic_path)
    }

    async fn create_bob_recording_rule(
        root: &std::path::Path,
    ) -> Result<tuliprox_repository::recording_rule_repository::RecordingRuleRepository, Box<dyn std::error::Error>>
    {
        let rule_repo = tuliprox_repository::recording_rule_repository::RecordingRuleRepository::new(root);
        rule_repo
            .create(shared::model::recording_rule::RecordingRule {
                id: "rule-bob".into(),
                owner_id: UserId::api("bob"),
                visibility: shared::model::recording_rule::RuleVisibility::Private,
                enabled: true,
                source: shared::model::recording_rule::RuleSource::new("main", "42", "input"),
                channel_id: None,
                body: shared::model::recording_rule::RuleBody::WeeklyTimeslot {
                    weekday: 1,
                    local_start_time: "20:00".to_string(),
                    duration_secs: 1800,
                    timezone: "UTC".to_string(),
                },
                pre_roll_secs: 0,
                post_roll_secs: 0,
                created_at: 1,
                updated_at: 1,
            })
            .await?;
        Ok(rule_repo)
    }

    /// Builds the app state of the bob delete tests: bob configured on
    /// target main, a writer token, and the api-proxy path in `dir`.
    /// With `persist_fails` a directory sits at the api-proxy path, so
    /// every save fails before publishing.
    fn bob_delete_test_state(
        dir: &tempfile::TempDir,
        issuer: &str,
        persist_fails: bool,
    ) -> Result<(Arc<crate::api::model::AppState>, String), Box<dyn std::error::Error>> {
        let backup_dir = dir.path().join("backup");
        std::fs::create_dir_all(&backup_dir)?;
        let web_ui = WebUiConfigDto {
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: issuer.to_owned(),
                secret: format!("{issuer}-secret"),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config {
            web_ui: Some((&web_ui).into()),
            backup_dir: Some(backup_dir.to_string_lossy().into_owned()),
            storage_dir: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let web_auth = config.web_ui.as_ref().unwrap().auth.as_ref().unwrap();
        let writer =
            create_jwt_web_user(web_auth, "admin", Permission::UserWrite.into(), 0, UserId::from("web:admin"))?;
        let app_state = create_test_app_state(config);
        let api_proxy_file = dir.path().join("api-proxy.yml");
        if persist_fails {
            std::fs::create_dir_all(&api_proxy_file)?;
        } else {
            std::fs::write(&api_proxy_file, b"")?;
        }
        {
            let mut paths = (**app_state.app_config.paths.load()).clone();
            paths.config_path = dir.path().to_string_lossy().into_owned();
            paths.api_proxy_file_path = api_proxy_file.to_string_lossy().into_owned();
            app_state.app_config.paths.store(Arc::new(paths));
        }
        let api_proxy_dto = shared::model::ApiProxyConfigDto {
            user: vec![shared::model::TargetUserDto {
                target: "main".to_string(),
                credentials: vec![shared::model::ProxyUserCredentialsDto {
                    username: "bob".to_string(),
                    password: "pass".to_string(),
                    music_id: Some("bob-id".to_string()),
                    ui_enabled: true,
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        app_state.app_config.set_api_proxy(ApiProxyConfig::from(&api_proxy_dto))?;
        Ok((app_state, writer))
    }

    /// Recreates one user through the API and returns its live
    /// credentials.
    async fn recreate_user_via_api(
        app_state: &Arc<crate::api::model::AppState>,
        writer: &str,
        username: &str,
        password: &str,
    ) -> Result<crate::model::ProxyUserCredentials, Box<dyn std::error::Error>> {
        let recreated = shared::model::ProxyUserCredentialsDto {
            username: username.to_string(),
            password: password.to_string(),
            ui_enabled: true,
            ..Default::default()
        };
        let router = v1_api_user_register_with_permissions(Router::new(), app_state).with_state(app_state.clone());
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/user/main")
                    .header("Authorization", format!("Bearer {writer}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from(serde_json::to_string(&recreated)?))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "recreate succeeds");
        let live = app_state.app_config.api_proxy.load_full().expect("live api proxy config");
        Ok(live
            .user
            .iter()
            .flat_map(|target| target.credentials.iter())
            .find(|user| user.username == username)
            .expect("recreated user is live")
            .as_ref()
            .clone())
    }

    /// With automatic writes off a user can still be in the other store. A deleted
    /// user or an old password must not come back from there on the next load.
    #[tokio::test]
    async fn saved_users_do_not_come_back_from_the_other_store() -> Result<(), Box<dyn std::error::Error>> {
        for use_user_db in [true, false] {
            let dir = tempfile::tempdir()?;
            let (app_state, writer) = bob_delete_test_state(&dir, "stores-test", false)?;
            {
                let mut cfg = (**app_state.app_config.config.load()).clone();
                cfg.config_auto_write_disabled = true;
                app_state.app_config.config.store(Arc::new(cfg));
            }
            let path = dir.path().join("api-proxy.yml");
            let sources = dir.path().join("source.yml");
            std::fs::write(&sources, "inputs: []\nsources: []\n")?;
            app_state.app_config.paths.rcu(|paths| {
                let mut next = (**paths).clone();
                next.sources_file_path = sources.to_string_lossy().into_owned();
                next
            });
            let server = "server:\n  - name: default\n    protocol: http\n    host: localhost\n    port: 8901\n    timezone: UTC\n    message: ''\n";
            let user = |name: &str| format!("      - username: {name}\n        password: pass\n");
            let users = format!("user:\n  - target: main\n    credentials:\n{}{}", user("bob"), user("carol"));
            std::fs::write(&path, format!("use_user_db: false\n{server}{users}"))?;
            let load = || async {
                crate::config_loader::read_api_proxy(&app_state.app_config, true).await.map(Option::unwrap_or_default)
            };
            if !use_user_db {
                let loaded = load().await?;
                crate::repository::store_api_user(&app_state.app_config, &loaded.user).await?;
            }
            let file_users = if use_user_db { users } else { "user: []\n".to_string() };
            std::fs::write(&path, format!("use_user_db: {use_user_db}\n{server}{file_users}"))?;
            app_state.app_config.set_api_proxy(load().await?)?;

            let router = v1_api_user_register_with_permissions(Router::new(), &app_state).with_state(app_state.clone());
            let carol = serde_json::json!({"username": "carol", "password": "changed"});
            for (method, uri, body) in
                [("DELETE", "/user/main/bob", Body::empty()), ("PUT", "/user/main", Body::from(carol.to_string()))]
            {
                let request = Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("Authorization", format!("Bearer {writer}"))
                    .header("Content-Type", "application/json")
                    .body(body)?;
                assert_eq!(router.clone().oneshot(request).await?.status(), StatusCode::OK, "{method} {use_user_db}");
            }

            let reloaded = load().await?;
            let users: Vec<(&str, &str)> = reloaded
                .user
                .iter()
                .flat_map(|target| &target.credentials)
                .map(|user| (user.username.as_str(), user.password.as_str()))
                .collect();
            assert_eq!(users, [("carol", "changed")], "use_user_db={use_user_db}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn delete_user_removes_settings_and_watch_progress_files() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (app_state, writer) = bob_delete_test_state(&dir, "delete-test", false)?;

        {
            let mut cfg = (**app_state.app_config.config.load()).clone();
            cfg.storage_dir = dir.path().to_string_lossy().into_owned();
            app_state.app_config.config.store(Arc::new(cfg));
        }

        let settings_owner =
            tuliprox_repository::user_settings_repository::SettingsOwner::authenticated(&UserId::api("bob"), "bob")?;
        let settings_path = tuliprox_repository::user_settings_repository::settings_path(dir.path(), &settings_owner)?;
        let progress_path = tuliprox_repository::watch_progress_repository::watch_progress_path(dir.path(), "bob")?;
        let favourites_path = tuliprox_repository::player_favourites_repository::favourites_path(dir.path(), "bob")?;
        let teams_path = tuliprox_repository::player_teams_repository::teams_path(dir.path(), "bob")?;

        if let Some(parent) = settings_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if let Some(parent) = favourites_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if let Some(parent) = teams_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&settings_path, b"preferences: {}\n")?;
        std::fs::write(&progress_path, b"[]")?;
        std::fs::write(&favourites_path, br#"[{"kind":"live","virtual_id":42,"added_at":1000}]"#)?;
        std::fs::write(
            &teams_path,
            br#"[{"id":"espn:football:12","name":"Kansas City Chiefs","league":"nfl","added_at":1000}]"#,
        )?;

        let rule_repo = create_bob_recording_rule(dir.path()).await?;

        assert!(settings_path.exists());
        assert!(progress_path.exists());
        assert!(favourites_path.exists());
        assert!(teams_path.exists());
        assert_eq!(rule_repo.list().await?.len(), 1);

        let subsonic_path = seed_bob_subsonic_state_and_change_password(&app_state, dir.path(), &writer).await?;
        seed_lastfm_pending(&app_state, "music:bob-id", "bob", "tok-bob");
        seed_lastfm_pending(&app_state, "music:carol-id", "carol", "tok-carol");

        let router = v1_api_user_register_with_permissions(Router::new(), &app_state).with_state(app_state.clone());
        let response = router
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/user/main/bob")
                    .header("Authorization", format!("Bearer {writer}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);

        assert!(!settings_path.exists(), "settings file should be removed on user deletion");
        assert!(!progress_path.exists(), "progress file should be removed on user deletion");
        assert!(!favourites_path.exists(), "favourites file should be removed on user deletion");
        assert!(!teams_path.exists(), "favourite teams file should be removed on user deletion");
        assert!(rule_repo.list().await?.is_empty(), "recording rules should be removed on user deletion");
        assert!(!subsonic_path.exists(), "subsonic state file should be removed on user deletion");
        assert!(
            !app_state.subsonic_users.usernames().iter().any(|name| name == "bob"),
            "cached subsonic entry should be retired on user deletion"
        );
        assert!(
            app_state.subsonic_users.snapshot("music:bob-id").await.is_err(),
            "deleted user state stays unconfigured"
        );
        assert!(app_state.subsonic_users.take_lastfm_pending("tok-bob").is_none(), "bob pending auth dropped");
        assert!(
            app_state.subsonic_users.take_lastfm_pending("tok-carol").is_some(),
            "other user pending auth unaffected"
        );
        let api_proxy = app_state.app_config.api_proxy.load();
        let creds = api_proxy.as_ref().unwrap().user[0].credentials.clone();
        assert!(creds.is_empty(), "user should be removed from credentials");

        // Recreate bob through the API: the new account gets a fresh
        // generated music id and starts with empty state.
        let recreated_user = recreate_user_via_api(&app_state, &writer, "bob", "pass2").await?;
        let music_id = recreated_user.music_id.clone().expect("recreated bob has a generated music id");
        assert_eq!(music_id.len(), 32, "generated music id is 128 bit hex");
        assert!(
            music_id.chars().all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase()),
            "generated music id is lowercase hex: {music_id}"
        );
        let recreated_key = recreated_user.music_state_key().expect("recreated bob has a music key");
        let fresh = app_state.subsonic_users.snapshot(&recreated_key).await?;
        assert!(fresh.starred.is_empty(), "recreated user inherits no stars");
        assert_eq!(fresh.listenbrainz_token, None, "recreated user inherits no ListenBrainz token");
        assert!(fresh.lastfm.is_none(), "recreated user inherits no Last.fm session");
        let favs = tuliprox_repository::player_favourites_repository::list_favourites(
            &favourites_path,
            &app_state.app_config.file_locks,
            None,
        )
        .await?;
        assert_eq!(favs, Vec::new(), "recreated user inherits no favourites");
        let teams =
            tuliprox_repository::player_teams_repository::list_teams(&teams_path, &app_state.app_config.file_locks)
                .await?;
        assert_eq!(teams, Vec::new(), "recreated user inherits no favourite teams");

        Ok(())
    }

    #[tokio::test]
    async fn failed_file_removal_still_cleans_up_and_blocks_recreate() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (app_state, writer) = bob_delete_test_state(&dir, "blocked-delete-test", false)?;
        {
            let mut cfg = (**app_state.app_config.config.load()).clone();
            cfg.storage_dir = dir.path().to_string_lossy().into_owned();
            app_state.app_config.config.store(Arc::new(cfg));
        }

        let settings_owner =
            tuliprox_repository::user_settings_repository::SettingsOwner::authenticated(&UserId::api("bob"), "bob")?;
        let settings_path = tuliprox_repository::user_settings_repository::settings_path(dir.path(), &settings_owner)?;
        let progress_path = tuliprox_repository::watch_progress_repository::watch_progress_path(dir.path(), "bob")?;
        let favourites_path = tuliprox_repository::player_favourites_repository::favourites_path(dir.path(), "bob")?;
        let teams_path = tuliprox_repository::player_teams_repository::teams_path(dir.path(), "bob")?;

        for path in [&settings_path, &progress_path, &favourites_path] {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, b"[]")?;
        }
        // A directory at the teams path cannot be removed or overwritten.
        std::fs::create_dir_all(&teams_path)?;
        std::fs::write(teams_path.join("entry"), b"leftover")?;

        let rule_repo = create_bob_recording_rule(dir.path()).await?;
        let mut events = app_state.event_manager.get_event_channel();

        let router = v1_api_user_register_with_permissions(Router::new(), &app_state).with_state(app_state.clone());
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/user/main/bob")
                    .header("Authorization", format!("Bearer {writer}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR, "the failed removal is reported");

        assert!(!settings_path.exists(), "settings removal still runs");
        assert!(!progress_path.exists(), "progress removal still runs");
        assert!(!favourites_path.exists(), "favourites removal still runs");
        assert!(rule_repo.list().await?.is_empty(), "recording rules still removed");
        let creds = app_state.app_config.api_proxy.load().as_ref().unwrap().user[0].credentials.clone();
        assert!(creds.is_empty(), "user is removed from credentials");

        let deleted_event = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                match events.recv().await {
                    Ok(shared::model::EventMessage::UserLifecycle(event))
                        if event.username.as_ref() == "bob"
                            && event.state == shared::model::UserLifecycleState::Deleted =>
                    {
                        break;
                    }
                    Ok(_) => {}
                    Err(err) => panic!("event channel failed: {err}"),
                }
            }
        })
        .await;
        assert!(deleted_event.is_ok(), "deletion event is sent despite the failed removal");

        // Recreating bob must refuse while the leftover teams entry cannot be cleared.
        let recreated = shared::model::ProxyUserCredentialsDto {
            username: "bob".to_string(),
            password: "pass2".to_string(),
            ui_enabled: true,
            ..Default::default()
        };
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/user/main")
                    .header("Authorization", format!("Bearer {writer}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from(serde_json::to_string(&recreated)?))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR, "create refuses uncleared leftovers");
        let api_proxy = app_state.app_config.api_proxy.load();
        assert!(
            !api_proxy.as_ref().unwrap().user.iter().flat_map(|t| &t.credentials).any(|c| c.username == "bob"),
            "refused create leaves no bob account"
        );

        // Once the obstacle is gone, bob can be created again and starts empty.
        std::fs::remove_dir_all(&teams_path)?;
        recreate_user_via_api(&app_state, &writer, "bob", "pass2").await?;
        let teams =
            tuliprox_repository::player_teams_repository::list_teams(&teams_path, &app_state.app_config.file_locks)
                .await?;
        assert_eq!(teams, Vec::new(), "recreated user inherits no teams");

        Ok(())
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn blocked_music_delete_still_removes_the_account_and_stays_best_effort(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let backup_dir = dir.path().join("backup");
        std::fs::create_dir_all(&backup_dir)?;
        let web_ui = WebUiConfigDto {
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "retire-test".to_owned(),
                secret: "retire-test-secret".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config {
            web_ui: Some((&web_ui).into()),
            backup_dir: Some(backup_dir.to_string_lossy().into_owned()),
            storage_dir: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let web_auth = config.web_ui.as_ref().unwrap().auth.as_ref().unwrap();
        let writer =
            create_jwt_web_user(web_auth, "admin", Permission::UserWrite.into(), 0, UserId::from("web:admin"))?;
        let app_state = create_test_app_state(config);
        let api_proxy_file = dir.path().join("api-proxy.yml");
        std::fs::write(&api_proxy_file, b"")?;
        {
            let mut paths = (**app_state.app_config.paths.load()).clone();
            paths.config_path = dir.path().to_string_lossy().into_owned();
            paths.api_proxy_file_path = api_proxy_file.to_string_lossy().into_owned();
            app_state.app_config.paths.store(Arc::new(paths));
        }
        let api_proxy_dto = shared::model::ApiProxyConfigDto {
            user: vec![shared::model::TargetUserDto {
                target: "main".to_string(),
                credentials: vec![shared::model::ProxyUserCredentialsDto {
                    username: "bob".to_string(),
                    password: "pass".to_string(),
                    music_id: Some("bob-id".to_string()),
                    ui_enabled: true,
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        app_state.app_config.set_api_proxy(ApiProxyConfig::from(&api_proxy_dto))?;
        app_state.subsonic_users.seed_accounts_for_test(&[("bob", Some("bob-id"))]);
        {
            let mut cfg = (**app_state.app_config.config.load()).clone();
            cfg.storage_dir = dir.path().to_string_lossy().into_owned();
            app_state.app_config.config.store(Arc::new(cfg));
        }
        let settings_owner =
            tuliprox_repository::user_settings_repository::SettingsOwner::authenticated(&UserId::api("bob"), "bob")?;
        let settings_path = tuliprox_repository::user_settings_repository::settings_path(dir.path(), &settings_owner)?;
        if let Some(parent) = settings_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&settings_path, b"preferences: {}\n")?;

        app_state
            .subsonic_users
            .update("music:bob-id", |data| {
                data.set_listenbrainz_token(Some("lb-bob".to_string()));
                Ok(())
            })
            .await?;
        app_state.subsonic_users.flush_user("music:bob-id").await?;
        let stem = hex::encode(blake3::hash(b"music:bob-id").as_bytes());
        let subsonic_path = dir.path().join("subsonic").join("users").join(format!("{stem}.db"));
        assert!(subsonic_path.exists(), "subsonic state file written");
        std::fs::remove_file(&subsonic_path)?;
        std::fs::create_dir(&subsonic_path)?;
        // A file inside the directory keeps it from being removed
        // as an empty dir: the explicit delete stays best effort.
        std::fs::write(subsonic_path.join("blocker"), b"blocked")?;

        let router = v1_api_user_register_with_permissions(Router::new(), &app_state).with_state(app_state.clone());
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/user/main/bob")
                    .header("Authorization", format!("Bearer {writer}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "blocked music delete does not fail the account delete");
        let api_proxy = app_state.app_config.api_proxy.load();
        let creds = api_proxy.as_ref().unwrap().user[0].credentials.clone();
        assert!(creds.is_empty(), "account removed although the music delete is blocked");
        assert!(!settings_path.exists(), "settings cleanup continues after the blocked music delete");
        assert!(
            app_state.subsonic_users.snapshot("music:bob-id").await.is_err(),
            "bob stays unconfigured after the delete"
        );
        assert!(subsonic_path.is_dir(), "the blocked directory stays where it is, best effort");
        assert!(subsonic_path.join("blocker").exists(), "the blocking file inside the directory was kept");
        let retired: Vec<std::path::PathBuf> = std::fs::read_dir(subsonic_path.parent().expect("users dir"))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.to_string_lossy().contains(".retired-"))
            .collect();
        assert!(retired.is_empty(), "nothing was moved aside by the delete: {retired:?}");
        let snapshots = app_state.subsonic_users.disk_snapshots().await;
        assert!(snapshots.iter().all(|listing| listing.username != "bob"), "no bob state lists after the delete");
        Ok(())
    }

    #[tokio::test]
    async fn delete_persist_failure_leaves_the_account_and_music_state_untouched(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (app_state, writer) = bob_delete_test_state(&dir, "persist-fail-test", true)?;
        app_state.subsonic_users.seed_accounts_for_test(&[("bob", Some("bob-id"))]);
        {
            let mut cfg = (**app_state.app_config.config.load()).clone();
            cfg.storage_dir = dir.path().to_string_lossy().into_owned();
            app_state.app_config.config.store(Arc::new(cfg));
        }
        app_state
            .subsonic_users
            .update("music:bob-id", |data| {
                data.set_starred("song-1".to_string(), 100);
                data.set_listenbrainz_token(Some("lb-bob".to_string()));
                Ok(())
            })
            .await?;
        app_state.subsonic_users.flush_user("music:bob-id").await?;
        let stem = hex::encode(blake3::hash(b"music:bob-id").as_bytes());
        let subsonic_path = dir.path().join("subsonic").join("users").join(format!("{stem}.db"));
        assert!(subsonic_path.exists(), "subsonic state file written");
        app_state.subsonic_users.store_lastfm_pending(
            "tok-bob".to_string(),
            "music:bob-id".to_string(),
            "bob".to_string(),
            i64::MAX / 4,
            1,
            app_state.subsonic_users.epoch("music:bob-id"),
        );
        app_state.subsonic_users.store_lastfm_pending(
            "tok-carol".to_string(),
            "music:carol-id".to_string(),
            "carol".to_string(),
            i64::MAX / 4,
            1,
            app_state.subsonic_users.epoch("music:carol-id"),
        );

        let router = v1_api_user_register_with_permissions(Router::new(), &app_state).with_state(app_state.clone());
        let response = router
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/user/main/bob")
                    .header("Authorization", format!("Bearer {writer}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR, "persist failure answers 500");
        let api_proxy = app_state.app_config.api_proxy.load();
        let creds = api_proxy.as_ref().unwrap().user[0].credentials.clone();
        assert_eq!(creds.len(), 1, "account untouched after persist failure");
        assert!(subsonic_path.exists(), "music state file untouched after persist failure");
        let kept = app_state.subsonic_users.snapshot("music:bob-id").await?;
        assert_eq!(kept.starred.get("song-1"), Some(&100), "music state untouched after persist failure");
        assert_eq!(kept.listenbrainz_token.as_deref(), Some("lb-bob"));
        assert!(app_state.subsonic_users.take_lastfm_pending("tok-bob").is_some(), "bob pending auth untouched");
        assert!(
            app_state.subsonic_users.take_lastfm_pending("tok-carol").is_some(),
            "other user pending auth untouched"
        );
        Ok(())
    }

    #[tokio::test]
    async fn create_user_with_duplicate_music_password_is_rejected_before_persist(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let backup_dir = dir.path().join("backup");
        std::fs::create_dir_all(&backup_dir)?;
        let web_ui = WebUiConfigDto {
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "duplicate-music-test".to_owned(),
                secret: "duplicate-music-test-secret".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config {
            web_ui: Some((&web_ui).into()),
            backup_dir: Some(backup_dir.to_string_lossy().into_owned()),
            storage_dir: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let web_auth = config.web_ui.as_ref().unwrap().auth.as_ref().unwrap();
        let writer =
            create_jwt_web_user(web_auth, "admin", Permission::UserWrite.into(), 0, UserId::from("web:admin"))?;
        let app_state = create_test_app_state(config);
        let api_proxy_file = dir.path().join("api-proxy.yml");
        std::fs::write(&api_proxy_file, b"")?;
        {
            let mut paths = (**app_state.app_config.paths.load()).clone();
            paths.config_path = dir.path().to_string_lossy().into_owned();
            paths.api_proxy_file_path = api_proxy_file.to_string_lossy().into_owned();
            app_state.app_config.paths.store(Arc::new(paths));
        }
        let api_proxy_dto = shared::model::ApiProxyConfigDto {
            user: vec![shared::model::TargetUserDto {
                target: "main".to_string(),
                credentials: vec![shared::model::ProxyUserCredentialsDto {
                    username: "alice".to_string(),
                    password: "alicepass".to_string(),
                    subsonic_password: Some("musicpass1".to_string()),
                    ui_enabled: true,
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        app_state.app_config.set_api_proxy(ApiProxyConfig::from(&api_proxy_dto))?;

        let router = v1_api_user_register_with_permissions(Router::new(), &app_state).with_state(app_state.clone());
        let duplicate = shared::model::ProxyUserCredentialsDto {
            username: "bob".to_string(),
            password: "bobpass".to_string(),
            subsonic_password: Some("musicpass1".to_string()),
            ui_enabled: true,
            ..Default::default()
        };
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/user/main")
                    .header("Authorization", format!("Bearer {writer}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from(serde_json::to_string(&duplicate)?))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "a duplicate music password must answer 400");
        let body = to_bytes(response.into_body(), 4096).await?;
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("subsonic_password"), "{text}");
        assert!(!text.contains("musicpass1"), "the secret must not reach the error: {text}");
        let live = app_state.app_config.api_proxy.load_full().expect("live api proxy config");
        let usernames: Vec<&str> =
            live.user.iter().flat_map(|target| target.credentials.iter().map(|user| user.username.as_str())).collect();
        assert_eq!(usernames, vec!["alice"], "the rejected user must not go live");
        Ok(())
    }

    #[tokio::test]
    async fn new_user_with_dot_username_is_rejected() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let backup_dir = dir.path().join("backup");
        std::fs::create_dir_all(&backup_dir)?;
        let web_ui = WebUiConfigDto {
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "dot-test".to_owned(),
                secret: "dot-test-secret".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config {
            web_ui: Some((&web_ui).into()),
            backup_dir: Some(backup_dir.to_string_lossy().into_owned()),
            storage_dir: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let web_auth = config.web_ui.as_ref().unwrap().auth.as_ref().unwrap();
        let writer =
            create_jwt_web_user(web_auth, "admin", Permission::UserWrite.into(), 0, UserId::from("web:admin"))?;
        let app_state = create_test_app_state(config);
        let api_proxy_file = dir.path().join("api-proxy.yml");
        std::fs::write(&api_proxy_file, b"")?;
        {
            let mut paths = (**app_state.app_config.paths.load()).clone();
            paths.config_path = dir.path().to_string_lossy().into_owned();
            paths.api_proxy_file_path = api_proxy_file.to_string_lossy().into_owned();
            app_state.app_config.paths.store(Arc::new(paths));
        }
        let router = v1_api_user_register_with_permissions(Router::new(), &app_state).with_state(app_state.clone());
        for username in [".", ".."] {
            let credential = shared::model::ProxyUserCredentialsDto {
                username: username.to_string(),
                password: "somepass".to_string(),
                ui_enabled: true,
                ..Default::default()
            };
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/user/main")
                        .header("Authorization", format!("Bearer {writer}"))
                        .header("Content-Type", "application/json")
                        .body(Body::from(serde_json::to_string(&credential)?))?,
                )
                .await?;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "username {username} must answer 400");
            let body = to_bytes(response.into_body(), 4096).await?;
            let text = String::from_utf8_lossy(&body);
            assert!(text.contains("not allowed"), "clear message expected: {text}");
        }
        assert!(app_state.app_config.api_proxy.load_full().is_none(), "dot users must not go live");
        Ok(())
    }

    #[tokio::test]
    async fn user_with_music_prefix_username_is_accepted_on_create_and_update() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let backup_dir = dir.path().join("backup");
        std::fs::create_dir_all(&backup_dir)?;
        let web_ui = WebUiConfigDto {
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "music-prefix-test".to_owned(),
                secret: "music-prefix-test-secret".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config {
            web_ui: Some((&web_ui).into()),
            backup_dir: Some(backup_dir.to_string_lossy().into_owned()),
            storage_dir: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let web_auth = config.web_ui.as_ref().unwrap().auth.as_ref().unwrap();
        let writer =
            create_jwt_web_user(web_auth, "admin", Permission::UserWrite.into(), 0, UserId::from("web:admin"))?;
        let app_state = create_test_app_state(config);
        let api_proxy_file = dir.path().join("api-proxy.yml");
        std::fs::write(&api_proxy_file, b"")?;
        {
            let mut paths = (**app_state.app_config.paths.load()).clone();
            paths.config_path = dir.path().to_string_lossy().into_owned();
            paths.api_proxy_file_path = api_proxy_file.to_string_lossy().into_owned();
            app_state.app_config.paths.store(Arc::new(paths));
        }
        let router = v1_api_user_register_with_permissions(Router::new(), &app_state).with_state(app_state.clone());
        let credential = shared::model::ProxyUserCredentialsDto {
            username: "music:evil".to_string(),
            password: "somepass".to_string(),
            ui_enabled: true,
            ..Default::default()
        };
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/user/main")
                    .header("Authorization", format!("Bearer {writer}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from(serde_json::to_string(&credential)?))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "a create with a music: username succeeds");
        let live = app_state.app_config.api_proxy.load_full().expect("live api proxy config");
        let evil = live
            .user
            .iter()
            .flat_map(|target| target.credentials.iter())
            .find(|user| user.username == "music:evil")
            .expect("the music: user is live");
        let music_id = evil.music_id.clone().expect("the create generated an id");
        assert_eq!(music_id.len(), 32);
        assert_ne!(music_id, "evil", "the generated id is not the username rest");
        let evil_key = evil.music_state_key().expect("the music: user has a music key");
        let fresh = app_state.subsonic_users.snapshot(&evil_key).await?;
        assert!(fresh.starred.is_empty(), "the music: user starts with empty state");

        // An update of the same account keeps working and keeps its id.
        let mut updated = credential.clone();
        updated.password = "newpass".to_string();
        let response = router
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/user/main")
                    .header("Authorization", format!("Bearer {writer}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from(serde_json::to_string(&updated)?))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "an update of a music: username succeeds");
        let live = app_state.app_config.api_proxy.load_full().expect("live api proxy config");
        let evil = live
            .user
            .iter()
            .flat_map(|target| target.credentials.iter())
            .find(|user| user.username == "music:evil")
            .expect("the music: user is still live");
        assert_eq!(evil.music_id.as_deref(), Some(music_id.as_str()), "the update keeps the generated id");
        Ok(())
    }

    #[tokio::test]
    async fn create_user_generates_music_id_starts_empty_and_leaves_stale_legacy_file(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let backup_dir = dir.path().join("backup");
        std::fs::create_dir_all(&backup_dir)?;
        let web_ui = WebUiConfigDto {
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "create-test".to_owned(),
                secret: "create-test-secret".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config {
            web_ui: Some((&web_ui).into()),
            backup_dir: Some(backup_dir.to_string_lossy().into_owned()),
            storage_dir: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let web_auth = config.web_ui.as_ref().unwrap().auth.as_ref().unwrap();
        let writer =
            create_jwt_web_user(web_auth, "admin", Permission::UserWrite.into(), 0, UserId::from("web:admin"))?;
        let app_state = create_test_app_state(config);
        let api_proxy_file = dir.path().join("api-proxy.yml");
        std::fs::write(&api_proxy_file, b"")?;
        {
            let mut paths = (**app_state.app_config.paths.load()).clone();
            paths.config_path = dir.path().to_string_lossy().into_owned();
            paths.api_proxy_file_path = api_proxy_file.to_string_lossy().into_owned();
            app_state.app_config.paths.store(Arc::new(paths));
        }
        {
            let mut cfg = (**app_state.app_config.config.load()).clone();
            cfg.storage_dir = dir.path().to_string_lossy().into_owned();
            app_state.app_config.config.store(Arc::new(cfg));
        }
        let state_file = |username: &str| {
            let stem = hex::encode(blake3::hash(username.as_bytes()).as_bytes());
            dir.path().join("subsonic").join("users").join(format!("{stem}.db"))
        };
        // Stale state of an earlier account with Alice's name.
        let alice_path = state_file("alice");
        if let Some(parent) = alice_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let stale = crate::api::model::UserStateData {
            username: "alice".to_string(),
            version: 9,
            starred: std::collections::HashMap::from([("song-old".to_string(), 100)]),
            listenbrainz_token: Some("lb-old".to_string()),
            lastfm: Some(crate::api::model::LastFmSessionData {
                session_key: "lf-old".to_string(),
                username: "lfalice".to_string(),
            }),
            ..crate::api::model::UserStateData::default()
        };
        crate::api::model::write_state_db_for_test(&alice_path, &stale);

        let router = v1_api_user_register_with_permissions(Router::new(), &app_state).with_state(app_state.clone());
        let create = |username: &str| {
            let credential = shared::model::ProxyUserCredentialsDto {
                username: username.to_string(),
                password: "somepass".to_string(),
                ui_enabled: true,
                ..Default::default()
            };
            Request::builder()
                .method("POST")
                .uri("/user/main")
                .header("Authorization", format!("Bearer {writer}"))
                .header("Content-Type", "application/json")
                .body(Body::from(serde_json::to_string(&credential).expect("credential json")))
                .expect("request")
        };
        let response = router.clone().oneshot(create("alice")).await?;
        assert_eq!(response.status(), StatusCode::OK, "create succeeds");
        assert!(alice_path.exists(), "the stale legacy file stays on disk, unreachable behind the generated id");
        let live = app_state.app_config.api_proxy.load_full().expect("live api proxy config");
        let alice_key = live
            .user
            .iter()
            .flat_map(|target| target.credentials.iter())
            .find(|user| user.username == "alice")
            .expect("alice is live")
            .music_state_key()
            .expect("alice has a generated music key");
        let fresh = app_state.subsonic_users.snapshot(&alice_key).await?;
        assert!(fresh.starred.is_empty(), "new user inherits no stars");
        assert_eq!(fresh.listenbrainz_token, None, "new user inherits no ListenBrainz token");
        assert!(fresh.lastfm.is_none(), "new user inherits no Last.fm session");

        // A directory where dave state would sit cannot block the
        // create: the account gets its own key and the directory
        // stays where it is.
        let dave_path = state_file("dave");
        std::fs::create_dir_all(&dave_path)?;
        let response = router.oneshot(create("dave")).await?;
        assert_eq!(response.status(), StatusCode::OK, "blocked stale state does not fail the create");
        let live = app_state.app_config.api_proxy.load_full().expect("live api proxy config");
        let usernames: Vec<&str> =
            live.user.iter().flat_map(|target| target.credentials.iter().map(|user| user.username.as_str())).collect();
        assert_eq!(usernames, vec!["alice", "dave"], "dave is created despite the blocked stale path");
        assert!(dave_path.is_dir(), "the blocked stale directory is untouched");
        Ok(())
    }

    #[tokio::test]
    async fn create_user_ignores_a_request_music_id() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let backup_dir = dir.path().join("backup");
        std::fs::create_dir_all(&backup_dir)?;
        let web_ui = WebUiConfigDto {
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "duplicate-music-id-test".to_owned(),
                secret: "duplicate-music-id-test-secret".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config {
            web_ui: Some((&web_ui).into()),
            backup_dir: Some(backup_dir.to_string_lossy().into_owned()),
            storage_dir: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let web_auth = config.web_ui.as_ref().unwrap().auth.as_ref().unwrap();
        let writer =
            create_jwt_web_user(web_auth, "admin", Permission::UserWrite.into(), 0, UserId::from("web:admin"))?;
        let app_state = create_test_app_state(config);
        let api_proxy_file = dir.path().join("api-proxy.yml");
        std::fs::write(&api_proxy_file, b"")?;
        {
            let mut paths = (**app_state.app_config.paths.load()).clone();
            paths.config_path = dir.path().to_string_lossy().into_owned();
            paths.api_proxy_file_path = api_proxy_file.to_string_lossy().into_owned();
            app_state.app_config.paths.store(Arc::new(paths));
        }
        let api_proxy_dto = shared::model::ApiProxyConfigDto {
            user: vec![shared::model::TargetUserDto {
                target: "main".to_string(),
                credentials: vec![shared::model::ProxyUserCredentialsDto {
                    username: "alice".to_string(),
                    password: "alicepass".to_string(),
                    music_id: Some("shared-music-id".to_string()),
                    ui_enabled: true,
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        app_state.app_config.set_api_proxy(ApiProxyConfig::from(&api_proxy_dto))?;

        let router = v1_api_user_register_with_permissions(Router::new(), &app_state).with_state(app_state.clone());
        let duplicate = shared::model::ProxyUserCredentialsDto {
            username: "mallory".to_string(),
            password: "mallorypass".to_string(),
            music_id: Some(" shared-music-id ".to_string()),
            ui_enabled: true,
            ..Default::default()
        };
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/user/main")
                    .header("Authorization", format!("Bearer {writer}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from(serde_json::to_string(&duplicate)?))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "a create with a request music id succeeds with a generated one");
        let live = app_state.app_config.api_proxy.load_full().expect("live api proxy config");
        let usernames: Vec<&str> =
            live.user.iter().flat_map(|target| target.credentials.iter().map(|user| user.username.as_str())).collect();
        assert_eq!(usernames, vec!["alice", "mallory"], "both users are live");
        let mallory = live
            .user
            .iter()
            .flat_map(|target| target.credentials.iter())
            .find(|user| user.username == "mallory")
            .expect("mallory is live");
        let generated = mallory.music_id.clone().expect("mallory got a generated id");
        assert_eq!(generated.len(), 32);
        assert_ne!(generated, "shared-music-id", "the request id is ignored on create");
        let alice = live
            .user
            .iter()
            .flat_map(|target| target.credentials.iter())
            .find(|user| user.username == "alice")
            .expect("alice is live");
        assert_eq!(alice.music_id.as_deref(), Some("shared-music-id"), "alice keeps her own id");
        Ok(())
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn update_without_music_id_keeps_the_stored_id_and_state() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let backup_dir = dir.path().join("backup");
        std::fs::create_dir_all(&backup_dir)?;
        let web_ui = WebUiConfigDto {
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "keep-music-id-test".to_owned(),
                secret: "keep-music-id-test-secret".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config {
            web_ui: Some((&web_ui).into()),
            backup_dir: Some(backup_dir.to_string_lossy().into_owned()),
            storage_dir: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let web_auth = config.web_ui.as_ref().unwrap().auth.as_ref().unwrap();
        let writer =
            create_jwt_web_user(web_auth, "admin", Permission::UserWrite.into(), 0, UserId::from("web:admin"))?;
        let app_state = create_test_app_state(config);
        let api_proxy_file = dir.path().join("api-proxy.yml");
        std::fs::write(&api_proxy_file, b"")?;
        {
            let mut paths = (**app_state.app_config.paths.load()).clone();
            paths.config_path = dir.path().to_string_lossy().into_owned();
            paths.api_proxy_file_path = api_proxy_file.to_string_lossy().into_owned();
            app_state.app_config.paths.store(Arc::new(paths));
        }
        let api_proxy_dto = shared::model::ApiProxyConfigDto {
            user: vec![shared::model::TargetUserDto {
                target: "main".to_string(),
                credentials: vec![shared::model::ProxyUserCredentialsDto {
                    username: "alice".to_string(),
                    password: "alicepass".to_string(),
                    music_id: Some("fixed-music-id".to_string()),
                    ui_enabled: true,
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        app_state.app_config.set_api_proxy(ApiProxyConfig::from(&api_proxy_dto))?;
        app_state.subsonic_users.sync_from_config(&app_state.app_config);
        app_state
            .subsonic_users
            .update("music:fixed-music-id", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await?;
        app_state.subsonic_users.flush_user("music:fixed-music-id").await?;

        let updated = shared::model::ProxyUserCredentialsDto {
            username: "alice".to_string(),
            password: "newpass".to_string(),
            ui_enabled: true,
            ..Default::default()
        };
        let router = v1_api_user_register_with_permissions(Router::new(), &app_state).with_state(app_state.clone());
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/user/main")
                    .header("Authorization", format!("Bearer {writer}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from(serde_json::to_string(&updated)?))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let live = app_state.app_config.api_proxy.load_full().expect("live api proxy config");
        let alice = live
            .user
            .iter()
            .flat_map(|target| target.credentials.iter())
            .find(|user| user.username == "alice")
            .expect("alice is live");
        assert_eq!(alice.music_id.as_deref(), Some("fixed-music-id"), "update without a music id keeps the stored id");
        let kept = app_state.subsonic_users.snapshot("music:fixed-music-id").await?;
        assert_eq!(kept.starred.get("song-1"), Some(&100), "update keeps the music state");

        // A request id on update is ignored too: the stored id wins,
        // so an edit can neither orphan the state nor steal a key.
        let mut forged = updated.clone();
        forged.password = "thirdpass".to_string();
        forged.music_id = Some("someone-elses-id".to_string());
        let response = router
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/user/main")
                    .header("Authorization", format!("Bearer {writer}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from(serde_json::to_string(&forged)?))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let live = app_state.app_config.api_proxy.load_full().expect("live api proxy config");
        let alice = live
            .user
            .iter()
            .flat_map(|target| target.credentials.iter())
            .find(|user| user.username == "alice")
            .expect("alice is live");
        assert_eq!(alice.music_id.as_deref(), Some("fixed-music-id"), "update ignores a foreign request id");
        let kept = app_state.subsonic_users.snapshot("music:fixed-music-id").await?;
        assert_eq!(kept.starred.get("song-1"), Some(&100), "the state stayed under the stored id");
        assert_eq!(app_state.subsonic_users.key_for_username("alice").as_deref(), Some("music:fixed-music-id"));
        Ok(())
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn update_assigns_a_music_id_when_the_stored_account_has_none() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let backup_dir = dir.path().join("backup");
        std::fs::create_dir_all(&backup_dir)?;
        let web_ui = WebUiConfigDto {
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "assign-music-id-test".to_owned(),
                secret: "assign-music-id-test-secret".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config {
            web_ui: Some((&web_ui).into()),
            backup_dir: Some(backup_dir.to_string_lossy().into_owned()),
            storage_dir: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let web_auth = config.web_ui.as_ref().unwrap().auth.as_ref().unwrap();
        let writer =
            create_jwt_web_user(web_auth, "admin", Permission::UserWrite.into(), 0, UserId::from("web:admin"))?;
        let app_state = create_test_app_state(config);
        let api_proxy_file = dir.path().join("api-proxy.yml");
        std::fs::write(&api_proxy_file, b"")?;
        {
            let mut paths = (**app_state.app_config.paths.load()).clone();
            paths.config_path = dir.path().to_string_lossy().into_owned();
            paths.api_proxy_file_path = api_proxy_file.to_string_lossy().into_owned();
            app_state.app_config.paths.store(Arc::new(paths));
        }
        let api_proxy_dto = shared::model::ApiProxyConfigDto {
            user: vec![shared::model::TargetUserDto {
                target: "main".to_string(),
                credentials: vec![shared::model::ProxyUserCredentialsDto {
                    username: "alice".to_string(),
                    password: "alicepass".to_string(),
                    ui_enabled: true,
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        app_state.app_config.set_api_proxy(ApiProxyConfig::from(&api_proxy_dto))?;
        app_state.subsonic_users.sync_from_config(&app_state.app_config);
        assert_eq!(app_state.subsonic_users.key_for_username("alice"), None, "no music state access without an id");

        let updated = shared::model::ProxyUserCredentialsDto {
            username: "alice".to_string(),
            password: "newpass".to_string(),
            ui_enabled: true,
            ..Default::default()
        };
        let router = v1_api_user_register_with_permissions(Router::new(), &app_state).with_state(app_state.clone());
        let response = router
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/user/main")
                    .header("Authorization", format!("Bearer {writer}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from(serde_json::to_string(&updated)?))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let live = app_state.app_config.api_proxy.load_full().expect("live api proxy config");
        let alice = live
            .user
            .iter()
            .flat_map(|target| target.credentials.iter())
            .find(|user| user.username == "alice")
            .expect("alice is live");
        let music_id = alice.music_id.clone().expect("a save assigns the missing music id");
        assert_eq!(music_id.len(), 32, "generated music id is 128 bit hex");
        let key = format!("music:{music_id}");
        assert_eq!(app_state.subsonic_users.key_for_username("alice").as_deref(), Some(key.as_str()));
        let fresh = app_state.subsonic_users.snapshot(&key).await?;
        assert!(fresh.starred.is_empty(), "the newly assigned account starts with empty state");
        Ok(())
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn delete_of_one_duplicate_id_account_keeps_the_survivor_state_file() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let backup_dir = dir.path().join("backup");
        std::fs::create_dir_all(&backup_dir)?;
        let web_ui = WebUiConfigDto {
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "duplicate-delete-test".to_owned(),
                secret: "duplicate-delete-test-secret".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config {
            web_ui: Some((&web_ui).into()),
            backup_dir: Some(backup_dir.to_string_lossy().into_owned()),
            storage_dir: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let web_auth = config.web_ui.as_ref().unwrap().auth.as_ref().unwrap();
        let writer =
            create_jwt_web_user(web_auth, "admin", Permission::UserWrite.into(), 0, UserId::from("web:admin"))?;
        let app_state = create_test_app_state(config);
        let api_proxy_file = dir.path().join("api-proxy.yml");
        std::fs::write(&api_proxy_file, b"")?;
        {
            let mut paths = (**app_state.app_config.paths.load()).clone();
            paths.config_path = dir.path().to_string_lossy().into_owned();
            paths.api_proxy_file_path = api_proxy_file.to_string_lossy().into_owned();
            app_state.app_config.paths.store(Arc::new(paths));
        }
        let credential = |username: &str, password: &str| shared::model::ProxyUserCredentialsDto {
            username: username.to_string(),
            password: password.to_string(),
            music_id: Some("shared-id".to_string()),
            ui_enabled: true,
            ..Default::default()
        };
        let api_proxy_dto = shared::model::ApiProxyConfigDto {
            user: vec![shared::model::TargetUserDto {
                target: "main".to_string(),
                credentials: vec![credential("alice", "alicepass"), credential("mallory", "mallorypass")],
            }],
            ..Default::default()
        };
        app_state.app_config.set_api_proxy_at_startup(ApiProxyConfig::from(&api_proxy_dto))?;
        app_state
            .subsonic_users
            .seed_accounts_for_test(&[("alice", Some("shared-id")), ("mallory", Some("shared-id"))]);
        let stem = hex::encode(blake3::hash(b"music:shared-id").as_bytes());
        let state_path = dir.path().join("subsonic").join("users").join(format!("{stem}.db"));
        std::fs::create_dir_all(state_path.parent().expect("users dir"))?;
        std::fs::write(&state_path, b"{}")?;

        let router = v1_api_user_register_with_permissions(Router::new(), &app_state).with_state(app_state.clone());
        let response = router
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/user/main/alice")
                    .header("Authorization", format!("Bearer {writer}"))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "deleting one colliding account succeeds");
        let live = app_state.app_config.api_proxy.load_full().expect("live api proxy config");
        let usernames: Vec<&str> =
            live.user.iter().flat_map(|target| target.credentials.iter().map(|user| user.username.as_str())).collect();
        assert_eq!(usernames, vec!["mallory"], "the survivor stays configured");
        assert!(state_path.exists(), "the survivor state file must survive the delete");
        Ok(())
    }

    async fn seed_bob_move_state(
        dir: &std::path::Path,
        locks: &tuliprox_core::utils::FileLockManager,
    ) -> Result<(std::path::PathBuf, std::path::PathBuf, std::path::PathBuf), Box<dyn std::error::Error>> {
        use shared::model::{WatchProgressKind, WatchProgressUpdateDto};
        use tuliprox_repository::{
            player_favourites_repository::{add_favourite, favourites_path},
            player_teams_repository::{add_team, teams_path},
            watch_progress_repository::{update_progress, watch_progress_path},
        };

        let fav_path = favourites_path(dir, "bob")?;
        let prog_path = watch_progress_path(dir, "bob")?;
        let teams_path = teams_path(dir, "bob")?;
        let progress = |position_secs, duration_secs, series_id| WatchProgressUpdateDto {
            position_secs,
            duration_secs: Some(duration_secs),
            watched: None,
            series_id,
            age_secs: None,
        };
        add_favourite(&fav_path, locks, shared::model::PlayerFavouriteKind::Movie, 101, 1000, || true).await?;
        add_favourite(&fav_path, locks, shared::model::PlayerFavouriteKind::Series, 202, 1001, || true).await?;
        add_team(
            &teams_path,
            locks,
            "espn:football:12".to_string(),
            "Kansas City Chiefs".to_string(),
            "nfl".to_string(),
            1004,
            || true,
        )
        .await?;
        update_progress(&prog_path, locks, WatchProgressKind::Movie, 101, progress(120, 3600, None), 1000, || true)
            .await?;
        update_progress(
            &prog_path,
            locks,
            WatchProgressKind::Episode,
            303,
            progress(90, 1800, Some(202)),
            1001,
            || true,
        )
        .await?;
        update_progress(&prog_path, locks, WatchProgressKind::Recording, 777, progress(45, 600, None), 1002, || true)
            .await?;
        Ok((fav_path, prog_path, teams_path))
    }

    async fn put_user_target(
        router: Router,
        writer: &str,
        target: &str,
        credential: &shared::model::ProxyUserCredentialsDto,
    ) -> Result<StatusCode, Box<dyn std::error::Error>> {
        let response = router
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/user/{target}"))
                    .header("Authorization", format!("Bearer {writer}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from(serde_json::to_string(credential)?))?,
            )
            .await?;
        Ok(response.status())
    }

    #[tokio::test]
    async fn move_user_to_another_target_clears_favourites_and_target_progress_keeping_recordings(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use shared::model::{WatchProgressDto, WatchProgressKind, WatchProgressUpdateDto};
        use tuliprox_repository::{
            player_favourites_repository::list_favourites,
            player_teams_repository::list_teams,
            watch_progress_repository::{delete_progress_one, get_progress_list, update_progress},
        };

        let dir = tempfile::tempdir()?;
        let (app_state, writer) = bob_delete_test_state(&dir, "move-test", false)?;
        let locks = &app_state.app_config.file_locks;
        let (fav_path, prog_path, teams_path) = seed_bob_move_state(dir.path(), locks).await?;
        let router = v1_api_user_register_with_permissions(Router::new(), &app_state).with_state(app_state.clone());

        // Same-target edit keeps all favourites and watch progress.
        let same_target = shared::model::ProxyUserCredentialsDto {
            username: "bob".to_string(),
            password: "newpass".to_string(),
            ui_enabled: true,
            ..Default::default()
        };
        assert_eq!(put_user_target(router.clone(), &writer, "main", &same_target).await?, StatusCode::OK);
        assert_eq!(list_favourites(&fav_path, locks, None).await?.len(), 2);
        assert_eq!(get_progress_list(&prog_path, locks, None, None, 100).await?.len(), 3);
        assert_eq!(list_teams(&teams_path, locks).await?.len(), 1);

        // Moving to another target when save fails leaves favourites and watch progress untouched.
        let fail_dir = tempfile::tempdir()?;
        let (fail_state, fail_writer) = bob_delete_test_state(&fail_dir, "move-fail-test", true)?;
        let fail_locks = &fail_state.app_config.file_locks;
        let (fail_fav_path, fail_prog_path, fail_teams_path) = seed_bob_move_state(fail_dir.path(), fail_locks).await?;
        let fail_router =
            v1_api_user_register_with_permissions(Router::new(), &fail_state).with_state(Arc::clone(&fail_state));
        assert_eq!(
            put_user_target(fail_router, &fail_writer, "other", &same_target).await?,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(list_favourites(&fail_fav_path, fail_locks, None).await?.len(), 2);
        assert_eq!(get_progress_list(&fail_prog_path, fail_locks, None, None, 100).await?.len(), 3);
        assert_eq!(list_teams(&fail_teams_path, fail_locks).await?.len(), 1);

        // Successful move clears favourites and movie/episode progress, keeping recording progress and the teams.
        assert_eq!(put_user_target(router.clone(), &writer, "other", &same_target).await?, StatusCode::OK);
        assert!(!fav_path.exists());
        assert_eq!(
            list_teams(&teams_path, locks).await?,
            vec![tuliprox_repository::player_teams_repository::FavouriteTeamEntry {
                id: "espn:football:12".to_string(),
                name: "Kansas City Chiefs".to_string(),
                league: "nfl".to_string(),
                added_at: 1004,
            }]
        );
        assert_eq!(list_favourites(&fav_path, locks, None).await?, Vec::new());
        assert_eq!(
            get_progress_list(&prog_path, locks, None, None, 100).await?,
            vec![WatchProgressDto {
                kind: WatchProgressKind::Recording,
                item_id: 777,
                position_secs: 45,
                duration_secs: Some(600),
                watched: false,
                series_id: None,
                updated_at: 1002,
            }]
        );

        // When only target-bound progress remains, moving again removes the progress file.
        let movie_progress = WatchProgressUpdateDto {
            position_secs: 60,
            duration_secs: Some(600),
            watched: None,
            series_id: None,
            age_secs: None,
        };
        update_progress(&prog_path, locks, WatchProgressKind::Movie, 999, movie_progress, 1003, || true).await?;
        delete_progress_one(&prog_path, locks, WatchProgressKind::Recording, 777).await?;
        assert_eq!(put_user_target(router, &writer, "third", &same_target).await?, StatusCode::OK);
        assert!(!prog_path.exists());
        assert_eq!(list_teams(&teams_path, locks).await?.len(), 1, "the teams stay over every move");
        Ok(())
    }

    async fn post_create_user(
        router: &Router,
        writer: &str,
        username: &str,
        password: &str,
        plan: &str,
        status: Option<shared::model::ProxyUserStatus>,
    ) -> Result<StatusCode, Box<dyn std::error::Error>> {
        let dto = shared::model::ProxyUserCredentialsDto {
            username: username.to_string(),
            password: password.to_string(),
            plan: Some(plan.to_string()),
            status,
            ui_enabled: true,
            ..Default::default()
        };
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/user/main")
                    .header("Authorization", format!("Bearer {writer}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from(serde_json::to_string(&dto)?))?,
            )
            .await?;
        Ok(response.status())
    }

    #[tokio::test]
    async fn create_user_on_expiry_and_status_plans_applies_plan_rules() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (app_state, writer) = bob_delete_test_state(&dir, "plan-expiry-test", false)?;
        let timed_no_status_dto = shared::model::UserPlanDto {
            name: "month_no_status".to_string(),
            expiry: Some("1M".to_string()),
            ..Default::default()
        };
        let timed_trial_dto = shared::model::UserPlanDto {
            name: "trial_week".to_string(),
            expiry: Some("7d".to_string()),
            status: Some(shared::model::ProxyUserStatus::Trial),
            ..Default::default()
        };
        let unlimited_active_dto = shared::model::UserPlanDto {
            name: "forever".to_string(),
            expiry: Some("unlimited".to_string()),
            status: Some(shared::model::ProxyUserStatus::Active),
            ..Default::default()
        };
        let mut api_proxy = (*app_state.app_config.api_proxy.load_full().expect("api proxy")).clone();
        api_proxy.set_plans(vec![
            Arc::new(tuliprox_core::model::UserPlan::from(&timed_no_status_dto)),
            Arc::new(tuliprox_core::model::UserPlan::from(&timed_trial_dto)),
            Arc::new(tuliprox_core::model::UserPlan::from(&unlimited_active_dto)),
        ]);
        app_state.app_config.set_api_proxy(api_proxy)?;

        let router = v1_api_user_register_with_permissions(Router::new(), &app_state).with_state(app_state.clone());

        let before = chrono::Utc::now().timestamp();
        assert_eq!(
            post_create_user(&router, &writer, "timed_plain_user", "pass1", "month_no_status", None).await?,
            StatusCode::OK
        );
        let after = chrono::Utc::now().timestamp();
        assert_eq!(
            post_create_user(&router, &writer, "trial_user", "pass2", "trial_week", None).await?,
            StatusCode::OK
        );
        assert_eq!(
            post_create_user(&router, &writer, "unlimited_user", "pass3", "forever", None).await?,
            StatusCode::OK
        );
        // Explicit user status wins over plan.status.
        assert_eq!(
            post_create_user(
                &router,
                &writer,
                "override_user",
                "pass4",
                "trial_week",
                Some(shared::model::ProxyUserStatus::Active),
            )
            .await?,
            StatusCode::OK
        );

        let live = app_state.app_config.api_proxy.load_full().expect("live api proxy");
        let timed_plain = live.get_user_credentials("timed_plain_user").expect("timed plain user saved");
        let duration = timed_no_status_dto.parsed_expiry().expect("expiry").expect("valid");
        let min_exp = duration.expiry_from(before).expect("min exp");
        let max_exp = duration.expiry_from(after).expect("max exp");
        let actual_exp = timed_plain.exp_date.expect("timed exp_date");
        assert!(actual_exp >= min_exp && actual_exp <= max_exp, "exp {actual_exp} not in [{min_exp}, {max_exp}]");
        assert_eq!(timed_plain.status, None, "timed plan without plan.status must not set Trial");

        let trial_user = live.get_user_credentials("trial_user").expect("trial user saved");
        assert!(trial_user.exp_date.is_some());
        assert_eq!(trial_user.status, Some(shared::model::ProxyUserStatus::Trial));

        let unlimited_user = live.get_user_credentials("unlimited_user").expect("unlimited user saved");
        assert_eq!(unlimited_user.exp_date, None);
        assert_eq!(unlimited_user.status, Some(shared::model::ProxyUserStatus::Active));

        let override_user = live.get_user_credentials("override_user").expect("override user saved");
        assert_eq!(override_user.status, Some(shared::model::ProxyUserStatus::Active));
        Ok(())
    }
}
