use super::super::routes::v1_api_config_register_with_permissions;
use axum::http::StatusCode;
use shared::model::{ApiProxyConfigDto, TargetUserDto};
use std::sync::Arc;

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn plans_save_racing_user_delete_never_republishes_deleted_user() -> Result<(), Box<dyn std::error::Error>> {
    use crate::{api::model::create_test_app_state, auth::create_jwt_web_user, model::Config};
    use axum::{
        body::{to_bytes, Body},
        http::Request,
        Router,
    };
    use shared::model::{
        Permission, PlansConfigDto, ProxyUserCredentialsDto, UserId, UserPlanDto, WebAuthConfigDto, WebUiConfigDto,
    };
    use std::time::Duration;
    use tower::ServiceExt;

    let dir = tempfile::tempdir()?;
    let backup_dir = dir.path().join("backup");
    std::fs::create_dir_all(&backup_dir)?;
    let web_ui = WebUiConfigDto {
        auth: Some(WebAuthConfigDto {
            enabled: true,
            issuer: "plans-race-test".to_owned(),
            secret: "plans-race-test-secret".to_owned(),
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
    let admin = create_jwt_web_user(
        web_auth,
        "admin",
        Permission::UserWrite | Permission::ConfigWrite,
        0,
        UserId::from("web:admin"),
    )?;

    let app_state = create_test_app_state(config);
    let api_proxy_file = dir.path().join("api-proxy.yml");
    std::fs::write(&api_proxy_file, b"")?;
    {
        let mut paths = (**app_state.app_config.paths.load()).clone();
        paths.config_path = dir.path().to_string_lossy().into_owned();
        paths.api_proxy_file_path = api_proxy_file.to_string_lossy().into_owned();
        app_state.app_config.paths.store(Arc::new(paths));
    }
    let published_dto = ApiProxyConfigDto {
        user: vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![
                ProxyUserCredentialsDto {
                    username: "alice".to_string(),
                    password: "alicepass".to_string(),
                    ui_enabled: true,
                    ..Default::default()
                },
                ProxyUserCredentialsDto {
                    username: "bob".to_string(),
                    password: "bobpass".to_string(),
                    ui_enabled: true,
                    ..Default::default()
                },
            ],
        }],
        ..Default::default()
    };
    app_state.app_config.set_api_proxy(crate::model::ApiProxyConfig::from(&published_dto))?;

    let user_router =
        crate::api::endpoints::v1_api_user::v1_api_user_register_with_permissions(Router::new(), &app_state);
    let config_router = v1_api_config_register_with_permissions(&app_state);
    let router = user_router.merge(config_router).with_state(app_state.clone());

    let plans_path = crate::config_loader::plans_file_path(&api_proxy_file.to_string_lossy());
    let plans_guard = app_state.app_config.file_locks.write_lock(&plans_path).await;

    let plans_body = serde_json::to_string(&PlansConfigDto {
        plans: vec![UserPlanDto { name: "pro".to_string(), ..Default::default() }],
    })?;
    let plans_router = router.clone();
    let plans_admin = admin.clone();
    let plans_task = tokio::spawn(async move {
        plans_router
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/config/plans")
                    .header("Authorization", format!("Bearer {plans_admin}"))
                    .header("Content-Type", "application/json")
                    .body(Body::from(plans_body))
                    .expect("plans request builds"),
            )
            .await
    });
    // The plans save must reach the plans lock through the api-proxy
    // lock: while this task holds the plans lock, the api-proxy lock
    // stays taken by the waiting save.
    let locks = &app_state.app_config.file_locks;
    tokio::time::timeout(Duration::from_secs(5), async {
        while locks.try_write_lock(&api_proxy_file).await.is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("plans save must hold the api-proxy lock while it waits for the plans lock");

    let delete_router = router.clone();
    let delete_admin = admin.clone();
    let delete_task = tokio::spawn(async move {
        delete_router
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/user/main/bob")
                    .header("Authorization", format!("Bearer {delete_admin}"))
                    .body(Body::empty())
                    .expect("delete request builds"),
            )
            .await
    });
    drop(plans_guard);

    let plans_response = tokio::time::timeout(Duration::from_secs(10), plans_task)
        .await
        .expect("plans save finished")
        .expect("plans request runs")?;
    assert_eq!(plans_response.status(), StatusCode::OK);
    let _ = to_bytes(plans_response.into_body(), 1024).await?;
    let delete_response = tokio::time::timeout(Duration::from_secs(10), delete_task)
        .await
        .expect("user delete finished")
        .expect("delete request runs")?;
    assert_eq!(delete_response.status(), StatusCode::OK);
    let _ = to_bytes(delete_response.into_body(), 1024).await?;

    let published = app_state.app_config.api_proxy.load();
    let published = published.as_ref().expect("published api proxy stays");
    let mut usernames: Vec<String> =
        published.user.iter().flat_map(|target| target.credentials.iter().map(|cred| cred.username.clone())).collect();
    usernames.sort();
    assert_eq!(usernames, vec!["alice".to_string()], "the deleted user never comes back");
    let plan_names: Vec<String> = published.plans.iter().map(|plan| plan.name.clone()).collect();
    assert_eq!(plan_names, vec!["pro".to_string()], "the plans save still applies");
    Ok(())
}
