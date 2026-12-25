use super::*;

fn api_claims(user: &str) -> shared::model::Claims {
    shared::model::Claims {
        username: user.to_string(),
        iss: "tuliprox".to_string(),
        iat: 0,
        exp: 0,
        roles: shared::model::RoleSet::new(),
        permissions: Permission::RecordingCreate | Permission::RecordingManage | Permission::RecordingShare,
        pwd_version: 0,
        subject_id: Some(UserId::from(format!("api:{user}"))),
        permission_schema_version: shared::model::CURRENT_PERMISSION_SCHEMA_VERSION,
        opened_by: None,
    }
}

/// Alice has the `private_recordings` feature switched off, bob keeps the default.
fn store_api_users(service: &RecordingService) {
    let user = |name: &str, private_recordings: Option<bool>| shared::model::ProxyUserCredentialsDto {
        username: name.to_string(),
        password: "pass".to_string(),
        ui_enabled: true,
        player_features: Some(shared::model::PlayerFeaturesDto {
            recording: Some(shared::model::PlayerRecordingLevel::Shared),
            private_recordings,
            ..Default::default()
        }),
        ..Default::default()
    };
    let api_proxy_dto = shared::model::ApiProxyConfigDto {
        user: vec![shared::model::TargetUserDto {
            target: "1".to_string(),
            credentials: vec![user("alice", Some(false)), user("bob", None)],
        }],
        ..Default::default()
    };
    service.app_config.api_proxy.store(Some(Arc::new(tuliprox_core::model::ApiProxyConfig::from(&api_proxy_dto))));
}

fn shared_live_input() -> CreateRecordingInput {
    let mut input = disk_test_input();
    input.visibility = RecordingVisibility::Shared;
    input
}

#[tokio::test]
async fn api_user_without_private_recordings_cannot_create_private() {
    let dir = tempfile::tempdir().expect("tempdir");
    let queue = Arc::new(RecordingQueue::new_persistent(dir.path(), dir.path()).expect("open repository"));
    let service = service_with_disk(dir.path(), &queue, None);
    store_api_users(&service);
    let alice = api_claims("alice");

    let private = service.create_recording(&alice, &disk_test_input()).await;
    assert_eq!(private.err(), Some(ServiceError::Forbidden));
    assert!(queue.scheduled.read().await.is_empty(), "a denied request must not schedule anything");

    let media = service.create_media_recording_idempotent(&alice, &media_input(), None).await;
    assert_eq!(media.err(), Some(ServiceError::Forbidden));
    assert!(queue.queue.lock().await.is_empty(), "a denied transfer must not be queued");

    let shared = service.create_recording(&alice, &shared_live_input()).await;
    assert!(shared.is_ok(), "shared creation stays allowed, got {shared:?}");
    assert_eq!(queue.scheduled.read().await.len(), 1);
}

#[tokio::test]
async fn api_user_with_private_recordings_can_create_private() {
    let dir = tempfile::tempdir().expect("tempdir");
    let queue = Arc::new(RecordingQueue::new_persistent(dir.path(), dir.path()).expect("open repository"));
    let service = service_with_disk(dir.path(), &queue, None);
    store_api_users(&service);

    let created = service.create_recording(&api_claims("bob"), &disk_test_input()).await;
    assert!(created.is_ok(), "default true allows private creation, got {created:?}");
    assert_eq!(queue.scheduled.read().await.len(), 1);
}

#[tokio::test]
async fn web_user_is_not_governed_by_private_recordings() {
    let dir = tempfile::tempdir().expect("tempdir");
    let queue = Arc::new(RecordingQueue::new_persistent(dir.path(), dir.path()).expect("open repository"));
    let service = service_with_disk(dir.path(), &queue, None);
    store_api_users(&service);

    // Same username as the flag-off API user, but a web subject.
    let created = service.create_recording(&creating_claims(), &disk_test_input()).await;
    assert!(created.is_ok(), "web users keep their role-based access, got {created:?}");
    assert_eq!(queue.scheduled.read().await.len(), 1);
}
