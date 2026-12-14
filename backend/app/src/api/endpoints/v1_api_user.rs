use crate::{
    api::{
        auth_middleware::permission_layer,
        model::AppState,
        panel_api::{sync_panel_api_alias_pool_for_target, target_has_alias_pool_min},
    },
    model::{ApiProxyConfig, ProxyUserCredentials, TargetUser},
    repository::store_api_user,
};
use axum::{response::IntoResponse, Router};
use serde_json::json;
use shared::{
    model::{
        permission::Permission, ApiProxyConfigDto, EventMessage, ProxyUserCredentialsDto, UserLifecycleEvent,
        UserLifecycleState,
    },
    utils::mask_credentials,
};
use std::{path::Path, sync::Arc};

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
    let api_proxy_file_path = {
        let paths = app_state.app_config.paths.load();
        paths.api_proxy_file_path.clone()
    };
    let _lock = app_state.app_config.file_locks.write_lock(Path::new(&api_proxy_file_path)).await;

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
    // Trial plans: new users without an explicit expiry get the trial window.
    if !is_update {
        if let Some(plan) = credential.plan.as_ref().and_then(|name| api_proxy.plans.iter().find(|p| p.name == *name)) {
            if let Some(trial_secs) = plan.t_trial_duration_secs {
                if credential.exp_date.is_none() {
                    let expires =
                        chrono::Utc::now().timestamp().saturating_add(i64::try_from(trial_secs).unwrap_or(i64::MAX));
                    credential.exp_date = Some(expires);
                }
                if credential.status.is_none() {
                    credential.status = Some(shared::model::ProxyUserStatus::Trial);
                }
            }
        }
    }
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

    if let Some((user_idx, user_target_idx)) = existing_user_position {
        let mut remove_empty_target = false;

        if user_target_idx == target_idx {
            // Update
            api_proxy.user[user_target_idx].credentials[user_idx] = Arc::clone(&new_user);
        } else {
            // Move: remove from old target and insert into new target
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

    // A new account starts with empty music state. Stale files of
    // an earlier account with the same name go before the user is
    // persisted; a failure creates nothing. An update or a move to
    // another target keeps the state.
    if !is_update {
        if let Err(err) = app_state.subsonic_users.prepare_new_user(&new_user.username).await {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
                .into_response();
        }
    }

    if new_api_proxy.use_user_db {
        if let Err(err) = store_api_user(&app_state.app_config, &new_api_proxy.user).await {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
                .into_response();
        }
    } else {
        let config = app_state.app_config.config.load();
        let backup_dir = config.get_backup_dir();
        let paths = app_state.app_config.paths.load();
        if let Some(err) = crate::api::endpoints::v1_api_config::intern_save_config_api_proxy(
            backup_dir.as_ref(),
            &ApiProxyConfigDto::from(&*new_api_proxy),
            paths.api_proxy_file_path.as_str(),
        )
        .await
        {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
                .into_response();
        }
    }

    // Update state after successful save
    if let Err(err) = app_state.app_config.set_api_proxy((*new_api_proxy).clone()) {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
            .into_response();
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
    if let Some(old_api_proxy) = app_state.app_config.api_proxy.load().clone() {
        let mut api_proxy = (*old_api_proxy).clone();
        let mut modified = false;

        for target_user in &mut api_proxy.user {
            if target_user.target == target_name {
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
            let persist_result = if new_api_proxy.use_user_db {
                store_api_user(&app_state.app_config, &new_api_proxy.user)
                    .await
                    .map(|_| ())
                    .map_err(|err| err.to_string())
            } else {
                let config = app_state.app_config.config.load();
                let backup_dir = config.get_backup_dir();
                let paths = app_state.app_config.paths.load();
                match crate::api::endpoints::v1_api_config::intern_save_config_api_proxy(
                    backup_dir.as_ref(),
                    &ApiProxyConfigDto::from(&*new_api_proxy),
                    paths.api_proxy_file_path.as_str(),
                )
                .await
                {
                    Some(err) => Err(err.to_string()),
                    None => Ok(()),
                }
            };
            if let Err(err) = persist_result {
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err})))
                    .into_response();
            }
            // The candidate passed validation above, so the publish
            // cannot fail on the same checks. A delete only removes
            // users and cannot add a collision.
            if let Err(err) = app_state.app_config.set_api_proxy((*new_api_proxy).clone()) {
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
                    .into_response();
            }
            // Published: the account removal is committed, so the
            // per-user Subsonic state (stars, playlists, scrobbling
            // credentials) goes away now. A failure keeps the delete
            // pending for the next disk scan and only logs; the
            // cleanups below continue. A password change does not
            // reach this path and keeps the state.
            if let Err(err) = app_state.subsonic_users.retire_user(&username).await {
                log::warn!("Music state of deleted user {username} not removed yet: {err}");
            }
            if let Err(err) =
                tuliprox_repository::user_settings_repository::remove_settings_unlocked(&settings_path, &settings_owner)
                    .await
            {
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
                    .into_response();
            }
            if let Err(err) =
                tuliprox_repository::watch_progress_repository::remove_progress_unlocked(&progress_path).await
            {
                return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
                    .into_response();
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
                    return (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        axum::Json(json!({"error": err.to_string()})),
                    )
                        .into_response();
                }
            }

            app_state.event_manager.send_event(EventMessage::UserLifecycle(UserLifecycleEvent::new(
                username.as_str().into(),
                target_name.as_str().into(),
                UserLifecycleState::Deleted,
            )));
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

    fn seed_lastfm_pending(app_state: &Arc<crate::api::model::AppState>, username: &str, token: &str) {
        app_state.subsonic_users.store_lastfm_pending(
            token.to_string(),
            username.to_string(),
            i64::MAX / 4,
            1,
            app_state.subsonic_users.epoch(username),
        );
    }

    async fn seed_bob_subsonic_state_and_change_password(
        app_state: &Arc<crate::api::model::AppState>,
        storage_root: &std::path::Path,
        writer: &str,
    ) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
        // Seed Subsonic state with scrobbling credentials for bob.
        app_state.subsonic_users.seed_accepted_for_test(&["bob"]);
        app_state
            .subsonic_users
            .update("bob", |data| {
                data.starred.insert("song-1".to_string(), 100);
                data.listenbrainz_token = Some("lb-bob".to_string());
                data.lastfm = Some(crate::api::model::LastFmSessionData {
                    session_key: "lf-bob".to_string(),
                    username: "lfbob".to_string(),
                });
                Ok(())
            })
            .await?;
        app_state.subsonic_users.flush_user("bob").await?;
        let stem = hex::encode(blake3::hash(b"bob").as_bytes());
        let subsonic_path = storage_root.join("subsonic").join("users").join(format!("{stem}.json"));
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
        let kept = app_state.subsonic_users.snapshot("bob").await?;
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

    #[tokio::test]
    async fn delete_user_removes_settings_and_watch_progress_files() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let backup_dir = dir.path().join("backup");
        std::fs::create_dir_all(&backup_dir)?;
        let web_ui = WebUiConfigDto {
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "delete-test".to_owned(),
                secret: "delete-test-secret".to_owned(),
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
                    ui_enabled: true,
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        app_state.app_config.set_api_proxy(ApiProxyConfig::from(&api_proxy_dto))?;

        {
            let mut cfg = (**app_state.app_config.config.load()).clone();
            cfg.storage_dir = dir.path().to_string_lossy().into_owned();
            app_state.app_config.config.store(Arc::new(cfg));
        }

        let settings_owner =
            tuliprox_repository::user_settings_repository::SettingsOwner::authenticated(&UserId::api("bob"), "bob")?;
        let settings_path = tuliprox_repository::user_settings_repository::settings_path(dir.path(), &settings_owner)?;
        let progress_path = tuliprox_repository::watch_progress_repository::watch_progress_path(dir.path(), "bob")?;

        if let Some(parent) = settings_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&settings_path, b"preferences: {}\n")?;
        std::fs::write(&progress_path, b"[]")?;

        let rule_repo = create_bob_recording_rule(dir.path()).await?;

        assert!(settings_path.exists());
        assert!(progress_path.exists());
        assert_eq!(rule_repo.list().await?.len(), 1);

        let subsonic_path = seed_bob_subsonic_state_and_change_password(&app_state, dir.path(), &writer).await?;
        seed_lastfm_pending(&app_state, "bob", "tok-bob");
        seed_lastfm_pending(&app_state, "carol", "tok-carol");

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
        assert!(rule_repo.list().await?.is_empty(), "recording rules should be removed on user deletion");
        assert!(!subsonic_path.exists(), "subsonic state file should be removed on user deletion");
        assert!(
            !app_state.subsonic_users.usernames().iter().any(|name| name == "bob"),
            "cached subsonic entry should be retired on user deletion"
        );
        assert!(app_state.subsonic_users.snapshot("bob").await.is_err(), "deleted user state stays tombstoned");
        assert!(app_state.subsonic_users.take_lastfm_pending("tok-bob").is_none(), "bob pending auth dropped");
        assert!(
            app_state.subsonic_users.take_lastfm_pending("tok-carol").is_some(),
            "other user pending auth unaffected"
        );
        app_state.subsonic_users.prepare_new_user("bob").await?;
        let fresh = app_state.subsonic_users.snapshot("bob").await?;
        assert!(fresh.starred.is_empty(), "recreated user inherits no stars");
        assert_eq!(fresh.listenbrainz_token, None, "recreated user inherits no ListenBrainz token");
        assert!(fresh.lastfm.is_none(), "recreated user inherits no Last.fm session");

        let api_proxy = app_state.app_config.api_proxy.load();
        let creds = api_proxy.as_ref().unwrap().user[0].credentials.clone();
        assert!(creds.is_empty(), "user should be removed from credentials");

        Ok(())
    }

    #[tokio::test]
    async fn blocked_music_delete_still_removes_the_account_and_a_scan_finishes_it(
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
                    ui_enabled: true,
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        app_state.app_config.set_api_proxy(ApiProxyConfig::from(&api_proxy_dto))?;
        app_state.subsonic_users.seed_accepted_for_test(&["bob"]);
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
            .update("bob", |data| {
                data.listenbrainz_token = Some("lb-bob".to_string());
                Ok(())
            })
            .await?;
        app_state.subsonic_users.flush_user("bob").await?;
        let stem = hex::encode(blake3::hash(b"bob").as_bytes());
        let subsonic_path = dir.path().join("subsonic").join("users").join(format!("{stem}.json"));
        assert!(subsonic_path.exists(), "subsonic state file written");
        std::fs::remove_file(&subsonic_path)?;
        std::fs::create_dir(&subsonic_path)?;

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
        assert!(creds.is_empty(), "account removed although the music delete is pending");
        assert!(!settings_path.exists(), "settings cleanup continues after the blocked music delete");
        assert!(app_state.subsonic_users.snapshot("bob").await.is_err(), "bob stays tombstoned while pending");

        std::fs::remove_dir(&subsonic_path)?;
        let snapshots = app_state.subsonic_users.disk_snapshots().await;
        assert!(snapshots.iter().all(|(name, _)| name != "bob"), "scan finishes the pending delete");
        assert!(app_state.subsonic_users.snapshot("bob").await.is_err(), "bob stays tombstoned after the scan");
        Ok(())
    }

    #[tokio::test]
    async fn delete_persist_failure_leaves_the_account_and_music_state_untouched(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let backup_dir = dir.path().join("backup");
        std::fs::create_dir_all(&backup_dir)?;
        let web_ui = WebUiConfigDto {
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "persist-fail-test".to_owned(),
                secret: "persist-fail-test-secret".to_owned(),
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
        // A directory at the api-proxy path makes the save fail.
        let api_proxy_file = dir.path().join("api-proxy.yml");
        std::fs::create_dir_all(&api_proxy_file)?;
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
                    ui_enabled: true,
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        app_state.app_config.set_api_proxy(ApiProxyConfig::from(&api_proxy_dto))?;
        app_state.subsonic_users.seed_accepted_for_test(&["bob"]);
        {
            let mut cfg = (**app_state.app_config.config.load()).clone();
            cfg.storage_dir = dir.path().to_string_lossy().into_owned();
            app_state.app_config.config.store(Arc::new(cfg));
        }
        app_state
            .subsonic_users
            .update("bob", |data| {
                data.starred.insert("song-1".to_string(), 100);
                data.listenbrainz_token = Some("lb-bob".to_string());
                Ok(())
            })
            .await?;
        app_state.subsonic_users.flush_user("bob").await?;
        let stem = hex::encode(blake3::hash(b"bob").as_bytes());
        let subsonic_path = dir.path().join("subsonic").join("users").join(format!("{stem}.json"));
        assert!(subsonic_path.exists(), "subsonic state file written");
        app_state.subsonic_users.store_lastfm_pending(
            "tok-bob".to_string(),
            "bob".to_string(),
            i64::MAX / 4,
            1,
            app_state.subsonic_users.epoch("bob"),
        );
        app_state.subsonic_users.store_lastfm_pending(
            "tok-carol".to_string(),
            "carol".to_string(),
            i64::MAX / 4,
            1,
            app_state.subsonic_users.epoch("carol"),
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
        let kept = app_state.subsonic_users.snapshot("bob").await?;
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
    async fn create_user_wipes_stale_music_state_and_a_blocked_prepare_creates_nothing(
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
            dir.path().join("subsonic").join("users").join(format!("{stem}.json"))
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
        std::fs::write(&alice_path, serde_json::to_vec(&stale)?)?;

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
        assert_eq!(response.status(), StatusCode::OK, "create succeeds after the wipe");
        assert!(!alice_path.exists(), "stale state file deleted on create");
        let fresh = app_state.subsonic_users.snapshot("alice").await?;
        assert!(fresh.starred.is_empty(), "new user inherits no stars");
        assert_eq!(fresh.listenbrainz_token, None, "new user inherits no ListenBrainz token");
        assert!(fresh.lastfm.is_none(), "new user inherits no Last.fm session");

        let dave_path = state_file("dave");
        std::fs::create_dir_all(&dave_path)?;
        let response = router.oneshot(create("dave")).await?;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR, "blocked prepare answers 500");
        let live = app_state.app_config.api_proxy.load_full().expect("live api proxy config");
        let usernames: Vec<&str> =
            live.user.iter().flat_map(|target| target.credentials.iter().map(|user| user.username.as_str())).collect();
        assert_eq!(usernames, vec!["alice"], "blocked create adds no user");
        std::fs::remove_dir(&dave_path)?;
        Ok(())
    }
}
