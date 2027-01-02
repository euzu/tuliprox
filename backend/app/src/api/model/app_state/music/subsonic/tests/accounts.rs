use super::*;

#[tokio::test(start_paused = true)]
async fn removed_key_file_is_not_recreated_by_a_delayed_flush() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            data.set_listenbrainz_token(Some("lb-secret".to_string()));
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:alice").await.expect("flush");
    store.store_lastfm_pending(
        "tok-1".to_string(),
        "music:alice".to_string(),
        "alice".to_string(),
        i64::MAX / 4,
        1,
        store.epoch("music:alice"),
    );
    // A second commit schedules a debounced flush; removing the
    // account before it fires must cancel that write for good.
    // The file from the first flush stays on disk unchanged: a
    // sync never deletes or moves state files.
    store
        .update("music:alice", |data| {
            data.set_starred("song-2".to_string(), 200);
            Ok(())
        })
        .await
        .expect("second commit");
    store.seed_accounts_for_test(&[("bob", Some("bob"))]);
    let kept_path = user_file(dir.path(), "music:alice");
    let kept = read_state_db(&kept_path);
    assert_eq!(kept.version, 1, "the removed account file stays on disk at the first flush version");
    assert_eq!(kept.starred.get("song-1"), Some(&100));
    assert!(!kept.starred.contains_key("song-2"), "the delayed flush wrote nothing after the removal");
    assert!(!store.usernames().iter().any(|name| name == "alice"), "cached entry dropped");
    assert!(store.take_lastfm_pending("tok-1").is_none(), "pending authorizations invalidated");
    for _ in 0..40 {
        tokio::time::advance(std::time::Duration::from_millis(250)).await;
        tokio::task::yield_now().await;
    }
    let after = read_state_db(&kept_path);
    assert_eq!(after.version, 1, "delayed flush did not touch the kept file");
    assert!(store.snapshot("music:alice").await.is_err(), "removed key loads nothing");
    store.seed_accounts_for_test(&[("alice", Some("fresh-id")), ("bob", Some("bob"))]);
    let fresh = store.snapshot("music:fresh-id").await.expect("recreated user loads");
    assert!(fresh.starred.is_empty(), "recreated user inherits no stars");
    assert_eq!(fresh.listenbrainz_token, None);
}

/// One startup-like pass over a temp config: the api-proxy file
/// carries the file user alice with the user DB active, and the
/// storage dir holds the state files of alice and of the DB user
/// bob. With `readable_db` the DB loads and holds alice only, so
/// the startup migration assigns her an id; without it the DB
/// file is garbage, the startup read keeps the file users only
/// and skips the migration. The username-keyed files stay on
/// disk either way. Returns `(bob file survives, alice
/// username-keyed file survives, alice id-keyed file survives,
/// alice music id, published usernames)`.
#[allow(clippy::too_many_lines)]
async fn startup_scenario(readable_db: bool) -> (bool, bool, bool, Option<String>, Vec<String>) {
    use arc_swap::{ArcSwap, ArcSwapAny};
    use std::sync::Arc as StdArc;
    use tuliprox_core::{
        model::{AppConfig, Config, MediaToolCapabilities, SourcesConfig},
        utils::FileLockManager,
    };

    let dir = TempDir::new().expect("temp dir");
    let config_dir = dir.path().join("config");
    let storage_dir = dir.path().join("storage");
    let users_dir = storage_dir.join("subsonic").join("users");
    tokio::fs::create_dir_all(&users_dir).await.expect("users dir");
    tokio::fs::create_dir_all(&config_dir).await.expect("config dir");
    let alice_file = user_file_for_key(&storage_dir, "alice");
    let bob_file = user_file_for_key(&storage_dir, "bob");
    tokio::fs::write(&alice_file, "{}").await.expect("alice state file");
    tokio::fs::write(&bob_file, "{}").await.expect("bob state file");

    let proxy_path = config_dir.join("api-proxy.yml");
    let yaml = "server:\n  - name: default\n    protocol: http\n    host: localhost\n    port: 8901\n    timezone: UTC\n    message: ''\n    path: /\nuse_user_db: true\nuser:\n  - target: default\n    credentials:\n      - username: alice\n        password: alicepass\n";
    tokio::fs::write(&proxy_path, yaml).await.expect("write api-proxy.yml");
    tokio::fs::write(config_dir.join("source.yml"), "inputs: []\nsources: []\n").await.expect("write source.yml");

    let paths = shared::model::ConfigPaths {
        home_path: String::new(),
        config_path: config_dir.to_string_lossy().into_owned(),
        storage_path: storage_dir.to_string_lossy().into_owned(),
        config_file_path: config_dir.join("config.yml").to_string_lossy().into_owned(),
        sources_file_path: config_dir.join("source.yml").to_string_lossy().into_owned(),
        mapping_file_path: None,
        mapping_files_used: None,
        template_file_path: None,
        template_files_used: None,
        failover_file_path: None,
        api_proxy_file_path: proxy_path.to_string_lossy().into_owned(),
        custom_stream_response_path: None,
    };
    let app_config = StdArc::new(AppConfig {
        config: StdArc::new(ArcSwap::from_pointee(Config {
            backup_dir: Some(config_dir.join("backup").to_string_lossy().into_owned()),
            ..Config::default()
        })),
        sources: StdArc::new(ArcSwap::from_pointee(SourcesConfig::default())),
        hdhomerun: StdArc::new(ArcSwapAny::default()),
        plugins: StdArc::default(),
        api_proxy: StdArc::new(ArcSwapAny::default()),
        paths: StdArc::new(ArcSwap::from_pointee(paths)),
        file_locks: StdArc::new(FileLockManager::default()),
        custom_stream_response: StdArc::new(ArcSwapAny::default()),
        access_token_secret: [0; 32],
        encrypt_secret: [0; 16],
        media_tools: StdArc::new(MediaToolCapabilities::new()),
        failover: StdArc::default(),
    });

    if readable_db {
        let alice_dto = shared::model::ProxyUserCredentialsDto {
            username: "alice".to_string(),
            password: "alicepass".to_string(),
            ..Default::default()
        };
        let db_users = vec![crate::model::TargetUser {
            target: "default".to_string(),
            credentials: vec![StdArc::new(crate::model::ProxyUserCredentials::from(&alice_dto))],
        }];
        crate::repository::store_api_user(&app_config, &db_users).await.expect("seed user db");
    } else {
        let db_path = crate::repository::get_api_user_db_path(&app_config);
        tokio::fs::write(&db_path, b"garbage bytes that are not a user database".repeat(64))
            .await
            .expect("write corrupt user db");
    }

    let proxy = crate::config_loader::read_api_proxy_config_at_startup(&app_config, true)
        .await
        .expect("startup read stays tolerant")
        .expect("api proxy found");
    app_config.set_api_proxy_at_startup(proxy).expect("startup publish");
    let usernames: Vec<String> = app_config
        .api_proxy
        .load()
        .as_ref()
        .map(|live| {
            live.user.iter().flat_map(|target| target.credentials.iter().map(|cred| cred.username.clone())).collect()
        })
        .unwrap_or_default();

    let music_id = app_config
        .api_proxy
        .load()
        .as_ref()
        .and_then(|live| {
            live.user.iter().flat_map(|target| target.credentials.iter()).find(|cred| cred.username == "alice")
        })
        .and_then(|cred| cred.music_id.clone());
    let alice_id_file =
        music_id.as_ref().is_some_and(|id| user_file_for_key(&storage_dir, &format!("music:{id}")).exists());

    let store = SubsonicUserState::open(storage_dir.clone(), None);
    store.sync_from_config(&app_config);
    (bob_file.exists(), alice_file.exists(), alice_id_file, music_id, usernames)
}

#[tokio::test]
async fn startup_with_unreadable_user_db_keeps_every_state_file() {
    let (bob_survives, alice_survives, alice_id_survives, music_id, usernames) = startup_scenario(false).await;
    assert_eq!(usernames, vec!["alice".to_string()], "the file accounts stay published");
    assert_eq!(music_id, None, "an incomplete startup list assigns no ids");
    assert!(alice_survives, "the configured account keeps its username-keyed state file");
    assert!(!alice_id_survives, "no id-keyed file appears without migration");
    assert!(bob_survives, "a DB user state file survives while the user DB could not be read");
}

#[tokio::test]
async fn startup_with_readable_user_db_assigns_id_and_keeps_every_state_file() {
    let (bob_survives, alice_survives, alice_id_survives, music_id, usernames) = startup_scenario(true).await;
    assert_eq!(usernames, vec!["alice".to_string()], "the merged accounts stay published");
    let music_id = music_id.expect("a complete startup list assigns the id");
    assert_eq!(music_id.len(), 32);
    assert!(alice_survives, "the username-keyed alice file is not moved by the migration");
    assert!(!alice_id_survives, "no id-keyed alice file appears from the migration");
    assert!(bob_survives, "an unreferenced state file stays on disk: nothing is swept at startup");
}

#[tokio::test]
async fn duplicate_music_ids_block_music_access_for_colliding_accounts_only() {
    let dir = TempDir::new().expect("temp dir");
    let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
    // Files for the colliding shared key and for bob sit on disk.
    for key in ["music:shared", "music:bob"] {
        let path = user_file_for_key(dir.path(), key);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        let data = UserStateData { username: "owner".to_string(), version: 1, ..UserStateData::default() };
        write_state_db(&path, &data);
    }
    // The account named `music:shared` carries no music id, so it
    // has no key and cannot collide with the shared id behind it.
    store.seed_accounts_for_test(&[
        ("alice", Some("shared")),
        ("mallory", Some("shared")),
        ("music:shared", None),
        ("carol", Some("legacy")),
        ("bob", Some("bob")),
    ]);

    assert_eq!(
        store.blocked_usernames_for_key("music:shared"),
        Some(vec!["alice".to_string(), "mallory".to_string()]),
        "both accounts behind the shared id are named"
    );
    assert_eq!(
        store.blocked_usernames_for_key("music:legacy"),
        None,
        "carol alone carries that id, so nothing is blocked"
    );
    assert!(!store.is_configured("music:shared"), "the shared id key serves nobody");
    assert!(store.is_configured("music:legacy"), "carol keeps her access under her own id key");
    assert!(store.is_configured("music:bob"), "an unrelated account keeps its access");
    assert_eq!(store.key_for_username("music:shared"), None, "the id-less account has no music state key");
    assert!(
        matches!(store.snapshot("music:shared").await, Err(UserStateError::Retired)),
        "shared snapshot fails closed"
    );
    assert!(
        matches!(
            store
                .update("music:shared", |data| {
                    data.set_starred("song-1".to_string(), 100);
                    Ok(())
                })
                .await,
            Err(UserStateError::Retired)
        ),
        "shared update fails closed"
    );
    // The disk listing runs before bob loads in memory: loaded
    // accounts skip the disk pass by design.
    let listing = store.disk_snapshots().await;
    assert_eq!(listing.len(), 1, "blocked files stay out of the disk listing: {listing:?}");
    assert_eq!(listing[0].username, "bob");
    let bob = store.snapshot("music:bob").await.expect("bob still loads");
    assert_eq!(bob.version, 1);
    assert_eq!(store.usernames(), vec!["bob".to_string()], "only bob lists as a loaded account");
}

#[test]
fn subject_handle_maps_to_its_own_account_only() {
    let dir = TempDir::new().expect("temp dir");
    let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
    let alice_handle = tuliprox_core::model::music_state_subject_handle("music:alice-id");
    assert_eq!(alice_handle.len(), 32);
    assert_eq!(store.account_for_handle(&alice_handle), None, "an unloaded store resolves nothing");
    store.seed_accounts_for_test(&[("alice", Some("alice-id")), ("bob", Some("bob-id"))]);
    assert_eq!(
        store.account_for_handle(&alice_handle),
        Some(("music:alice-id".to_string(), "alice".to_string())),
        "the handle of one key maps to that key's account"
    );
    let bob_handle = tuliprox_core::model::music_state_subject_handle("music:bob-id");
    assert_eq!(
        store.account_for_handle(&bob_handle),
        Some(("music:bob-id".to_string(), "bob".to_string())),
        "the other account keeps its own handle"
    );
    assert_eq!(
        store.account_for_handle(&tuliprox_core::model::music_state_subject_handle("music:unknown-id")),
        None,
        "an unknown handle resolves nothing"
    );
    assert_eq!(store.account_for_handle(&"0".repeat(32)), None, "a zero handle resolves nothing");
    // A recreated account carries a new key and a new handle, so
    // the old handle stops resolving in the same sync.
    store.seed_accounts_for_test(&[("alice", Some("alice-id2")), ("bob", Some("bob-id"))]);
    assert_eq!(store.account_for_handle(&alice_handle), None, "the recreated account's old handle is gone");
    let new_handle = tuliprox_core::model::music_state_subject_handle("music:alice-id2");
    assert_eq!(
        store.account_for_handle(&new_handle),
        Some(("music:alice-id2".to_string(), "alice".to_string())),
        "the recreated account resolves under its new handle"
    );
}

#[test]
fn fire_scrobble_keeps_the_captured_epoch() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    store.set_scrobble_hook(Some(Arc::new(RecordingHook { events: Arc::clone(&events) })));
    store.fire_scrobble(&ScrobbleEvent {
        key: "music:alice".to_string(),
        username: "alice".to_string(),
        track_id: "song-2".to_string(),
        played_at_ms: 42,
        submission: true,
        epoch: 7,
    });
    let recorded = events.lock().expect("hook lock").clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].epoch, 7, "the hook receives the epoch captured at acceptance");
}

#[tokio::test]
async fn unconfigured_key_calls_leave_no_entry_behind() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:alice").await.expect("flush");
    store.seed_accounts_for_test(&[("bob", Some("bob"))]);
    let has_entry = |store: &SubsonicUserState| store.users.lock().expect("users lock").contains_key("music:alice");
    assert!(!has_entry(&store), "removal drops the entry");
    assert!(matches!(store.snapshot("music:alice").await, Err(UserStateError::Retired)), "snapshot retired");
    assert!(!has_entry(&store), "snapshot leaves no zombie entry");
    assert!(matches!(store.read("music:alice", |_| ()).await, Err(UserStateError::Retired)), "read retired");
    assert!(!has_entry(&store), "read leaves no zombie entry");
    assert!(matches!(store.update("music:alice", |_| Ok(())).await, Err(UserStateError::Retired)), "update retired");
    assert!(!has_entry(&store), "update leaves no zombie entry");
    assert!(matches!(store.flush_user("music:alice").await, Err(UserStateError::Retired)), "flush retired");
    assert!(!has_entry(&store), "flush leaves no zombie entry");
    assert!(
        matches!(store.read_if_epoch("music:alice", 0, |_| ()).await, Err(UserStateError::Retired)),
        "read_if_epoch retired"
    );
    assert!(!has_entry(&store), "read_if_epoch leaves no zombie entry");
    assert!(
        matches!(store.update_if_epoch("music:alice", 0, |_| Ok(())).await, Err(UserStateError::Retired)),
        "update_if_epoch retired"
    );
    assert!(!has_entry(&store), "update_if_epoch leaves no zombie entry");
}

#[tokio::test]
async fn update_that_races_removal_is_rejected() {
    use std::future::Future as _;
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:alice").await.expect("flush");
    let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeDataLock);
    let mut pending = std::pin::pin!(store.update("music:alice", |data| {
        data.set_starred("song-2".to_string(), 200);
        Ok(())
    }));
    let waker = std::task::Waker::noop();
    let mut context = std::task::Context::from_waker(waker);
    for _ in 0..5000 {
        if hold.entered_count() >= 1 {
            break;
        }
        let _ = pending.as_mut().poll(&mut context);
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(hold.entered_count(), 1, "update parks before the data lock");
    store.seed_accounts_for_test(&[("bob", Some("bob"))]);
    hold.release();
    let mut result = None;
    for _ in 0..5000 {
        if let std::task::Poll::Ready(outcome) = pending.as_mut().poll(&mut context) {
            result = Some(outcome);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    let result = result.expect("update finishes");
    assert!(matches!(result, Err(UserStateError::Retired)), "racing update is rejected: {result:?}");
}

#[tokio::test]
async fn read_that_races_removal_is_rejected() {
    use std::future::Future as _;
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:alice").await.expect("flush");
    let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeDataLock);
    let mut pending = std::pin::pin!(store.read("music:alice", |data| data.starred.clone()));
    let waker = std::task::Waker::noop();
    let mut context = std::task::Context::from_waker(waker);
    for _ in 0..5000 {
        if hold.entered_count() >= 1 {
            break;
        }
        let _ = pending.as_mut().poll(&mut context);
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(hold.entered_count(), 1, "read parks before the data lock");
    store.seed_accounts_for_test(&[("bob", Some("bob"))]);
    hold.release();
    let mut result = None;
    for _ in 0..5000 {
        if let std::task::Poll::Ready(outcome) = pending.as_mut().poll(&mut context) {
            result = Some(outcome);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    let result = result.expect("read finishes");
    assert!(matches!(result, Err(UserStateError::Retired)), "racing read is rejected: {result:?}");
}

#[tokio::test]
async fn removed_key_state_fails_closed() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:alice").await.expect("flush");
    store.seed_accounts_for_test(&[("bob", Some("bob"))]);
    assert!(store.snapshot("music:alice").await.is_err(), "unconfigured snapshot must fail");
    assert!(
        store
            .update("music:alice", |data| {
                data.set_starred("song-2".to_string(), 200);
                Ok(())
            })
            .await
            .is_err(),
        "unconfigured update must fail"
    );
    assert!(store.flush_user("music:alice").await.is_err(), "unconfigured flush must fail");
    let kept = read_state_db(&user_file(dir.path(), "music:alice"));
    assert_eq!(kept.version, 1, "the kept file was not rewritten after the removal");
    assert!(!kept.starred.contains_key("song-2"));
}

#[tokio::test]
async fn unconfigured_never_loaded_key_fails_closed() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    assert!(store.snapshot("music:ghost").await.is_err(), "unconfigured ghost snapshot must fail");
    assert!(
        store
            .update("music:ghost", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await
            .is_err(),
        "unconfigured ghost update must fail"
    );
}

#[tokio::test]
async fn epoch_changes_on_removal_and_stale_commits_are_rejected() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let first_epoch = store.epoch("music:alice");
    store
        .update_if_epoch("music:alice", first_epoch, |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit at current epoch");
    store.seed_accounts_for_test(&[("bob", Some("bob"))]);
    store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
    let second_epoch = store.epoch("music:alice");
    assert_ne!(second_epoch, first_epoch, "removal and re-add assigns a fresh incarnation");
    assert!(second_epoch > first_epoch, "incarnation ids only grow");
    let stale = store
        .update_if_epoch("music:alice", first_epoch, |data| {
            data.set_starred("song-2".to_string(), 200);
            Ok(())
        })
        .await;
    assert!(matches!(stale, Err(UserStateError::Stale)), "old epoch commit rejected: {stale:?}");
    store
        .update_if_epoch("music:alice", second_epoch, |data| {
            data.set_starred("song-3".to_string(), 300);
            Ok(())
        })
        .await
        .expect("commit at recreated epoch");
    let fresh = store.snapshot("music:alice").await.expect("snapshot");
    assert!(!fresh.starred.contains_key("song-2"), "stale commit stored nothing");
    assert_eq!(fresh.starred.get("song-3"), Some(&300));
    assert!(!fresh.starred.contains_key("song-1"), "recreated user inherits no stars");
}

#[tokio::test]
async fn lastfm_attempts_never_repeat_across_recreation() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let (first_attempt, first_epoch) = store.begin_lastfm_auth("music:alice").await.expect("first begin");
    let (bob_attempt, _) = store.begin_lastfm_auth("music:bob").await.expect("bob begin");
    assert_eq!(bob_attempt, first_attempt + 1, "attempts come from one store-wide counter");
    store.seed_accounts_for_test(&[("bob", Some("bob"))]);
    store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
    let (second_attempt, second_epoch) = store.begin_lastfm_auth("music:alice").await.expect("second begin");
    assert_eq!(second_attempt, bob_attempt + 1, "recreated user never reuses an attempt number");
    assert_ne!(second_epoch, first_epoch);
    let pending_epoch = store.epoch("music:alice");
    assert_eq!(pending_epoch, second_epoch);
}

#[tokio::test]
async fn account_without_music_id_has_no_music_state_access() {
    let dir = TempDir::new().expect("temp dir");
    // A username-keyed file sits on disk for alice, who carries
    // no music id in this store.
    let username_path = user_file_for_key(dir.path(), "alice");
    std::fs::create_dir_all(username_path.parent().expect("parent")).expect("users dir");
    let stored = UserStateData {
        username: "alice".to_string(),
        version: 3,
        starred: std::collections::HashMap::from([("song-old".to_string(), 100)]),
        ..UserStateData::default()
    };
    write_state_db(&username_path, &stored);
    let stored_bytes = std::fs::read(&username_path).expect("stored db");
    let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
    store.seed_accounts_for_test(&[("alice", None), ("bob", Some("bob"))]);

    assert_eq!(store.key_for_username("alice"), None, "an account without a music id has no state key");
    assert!(
        matches!(store.snapshot("alice").await, Err(UserStateError::Retired)),
        "no state loads through the username"
    );
    assert!(
        matches!(store.snapshot("music:alice").await, Err(UserStateError::Retired)),
        "no state loads through a key the account does not carry"
    );
    let listing = store.disk_snapshots().await;
    assert!(listing.is_empty(), "the username-keyed file stays out of the listing: {listing:?}");
    assert_eq!(
        std::fs::read(&username_path).expect("username-keyed file stays"),
        stored_bytes,
        "the username-keyed file is untouched"
    );
    let bob = store.snapshot("music:bob").await.expect("bob loads");
    assert_eq!(bob.version, 0, "an account with a music id starts empty beside the stale file");
}

#[tokio::test]
async fn music_id_rename_keeps_state_and_shows_current_name() {
    let dir = TempDir::new().expect("temp dir");
    let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
    store.seed_accounts_for_test(&[("alice", Some("id-1")), ("bob", Some("bob"))]);
    store
        .update("music:id-1", |data| {
            data.set_starred("song-1".to_string(), 100);
            data.set_listenbrainz_token(Some("lb-secret".to_string()));
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:id-1").await.expect("flush");
    let music_path = user_file_for_key(dir.path(), "music:id-1");
    assert!(music_path.exists(), "music id account writes its own file");
    assert!(!user_file(dir.path(), "alice").exists(), "no username-keyed file for a music id account");

    store.seed_accounts_for_test(&[("alice2", Some("id-1")), ("bob", Some("bob"))]);
    let renamed = store.snapshot("music:id-1").await.expect("renamed account loads");
    assert_eq!(renamed.username, "alice2");
    assert_eq!(renamed.starred.get("song-1"), Some(&100), "rename keeps the stars");
    assert_eq!(renamed.listenbrainz_token.as_deref(), Some("lb-secret"), "rename keeps scrobbling");
    assert_eq!(store.usernames(), vec!["alice2".to_string()], "listing shows only the new name");

    let fresh = SubsonicUserState::open(dir.path().to_path_buf(), None);
    fresh.seed_accounts_for_test(&[("alice2", Some("id-1")), ("bob", Some("bob"))]);
    let listing = fresh.disk_snapshots().await;
    assert_eq!(listing.len(), 1);
    assert_eq!(listing[0].username, "alice2", "disk listing shows the current username");
    assert_eq!(listing[0].playlists.len(), 0);
}

#[tokio::test]
async fn recreated_music_id_starts_empty_and_old_file_stays_on_disk() {
    let dir = TempDir::new().expect("temp dir");
    let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
    store.seed_accounts_for_test(&[("alice", Some("id-1")), ("bob", Some("bob"))]);
    store
        .update("music:id-1", |data| {
            data.set_starred("song-1".to_string(), 100);
            data.set_listenbrainz_token(Some("lb-secret".to_string()));
            data.set_lastfm(Some(super::LastFmSessionData {
                session_key: "lf-secret".to_string(),
                username: "lfalice".to_string(),
            }));
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:id-1").await.expect("flush");
    let old_path = user_file_for_key(dir.path(), "music:id-1");
    assert!(old_path.exists());

    store.seed_accounts_for_test(&[("bob", Some("bob"))]);
    assert!(matches!(store.snapshot("music:id-1").await, Err(UserStateError::Retired)), "old key fails closed");
    assert!(old_path.exists(), "a removed id-keyed file stays on disk, unreachable behind its random id");

    store.seed_accounts_for_test(&[("alice", Some("id-2")), ("bob", Some("bob"))]);
    let fresh = store.snapshot("music:id-2").await.expect("recreated account loads");
    assert!(fresh.starred.is_empty(), "recreated account inherits no stars");
    assert_eq!(fresh.listenbrainz_token, None, "recreated account inherits no ListenBrainz token");
    assert!(fresh.lastfm.is_none(), "recreated account inherits no Last.fm session");
}

#[tokio::test]
async fn sync_never_deletes_or_moves_files() {
    let dir = TempDir::new().expect("temp dir");
    let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
    store.seed_accounts_for_test(&[("alice", Some("alice")), ("carol", Some("id-1"))]);
    for key in ["music:alice", "music:id-1", "ghost"] {
        let path = user_file_for_key(dir.path(), key);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        std::fs::write(&path, b"{}").expect("state file");
    }
    // A username-keyed file for alice sits beside her id-keyed
    // file. It belongs to no key and must never be read or moved.
    let username_path = user_file_for_key(dir.path(), "alice");
    let stale = UserStateData {
        username: "alice".to_string(),
        version: 9,
        starred: std::collections::HashMap::from([("song-old".to_string(), 100)]),
        ..UserStateData::default()
    };
    write_state_db(&username_path, &stale);
    let stale_bytes = std::fs::read(&username_path).expect("username-keyed file");
    let alice_sidecar = {
        let mut name = user_file(dir.path(), "music:alice").into_os_string();
        name.push(".corrupt-1");
        PathBuf::from(name)
    };
    std::fs::write(&alice_sidecar, b"evidence").expect("alice sidecar");
    let ghost_path = user_file_for_key(dir.path(), "ghost");

    // Removing every account deletes and moves nothing: the
    // id-keyed files, the sidecar, the username-keyed file and
    // the never-configured ghost file all stay put.
    store.seed_accounts_for_test(&[]);
    assert!(user_file(dir.path(), "music:alice").exists(), "the removed id-keyed file stays on disk");
    assert!(alice_sidecar.exists(), "the sidecar stays put");
    assert_eq!(
        std::fs::read(&username_path).expect("username-keyed file stays"),
        stale_bytes,
        "the username-keyed file is untouched"
    );
    assert!(user_file_for_key(dir.path(), "music:id-1").exists(), "the removed carol file stays on disk");
    assert!(ghost_path.exists(), "an unconfigured file stays on disk");

    // A re-added account under the same id loads its id-keyed
    // file again; the username-keyed file beside it is ignored.
    store.seed_accounts_for_test(&[("alice", Some("alice"))]);
    let fresh = store.snapshot("music:alice").await.expect("re-added account loads");
    assert_eq!(fresh.version, 0);
    assert!(fresh.starred.is_empty(), "the username-keyed file is never read");
}

#[tokio::test]
async fn delete_state_waits_for_an_in_flight_flush_and_removes_the_file() {
    let dir = TempDir::new().expect("temp dir");
    let store = Arc::new(test_store(dir.path()));
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:alice").await.expect("first flush");
    store
        .update("music:alice", |data| {
            data.set_starred("song-2".to_string(), 200);
            Ok(())
        })
        .await
        .expect("second commit");
    let path = user_file(dir.path(), "music:alice");
    assert!(path.exists(), "the first flush wrote the file");

    // Hold the entry write lock like a flush writing right now,
    // queue a second flush behind it, then run the delete the
    // way the endpoint does: sync the account away, delete its
    // state. The delete must wait for both writers and still
    // leave no file behind.
    let entry = store.entry_for("music:alice");
    let guard = entry.write_lock.lock().await;
    let flush_store = Arc::clone(&store);
    let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    store.seed_accounts_for_test(&[("bob", Some("bob"))]);
    let delete_store = Arc::clone(&store);
    let delete = tokio::spawn(async move { delete_store.delete_state_for_key("music:alice").await });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(!delete.is_finished(), "the delete waits for the in-flight flush");
    // The flush queued first writes its version, then the
    // delete acquires the lock, retires the entry, and unlinks.
    drop(guard);
    let _ = flush.await.expect("flush task");
    delete.await.expect("delete task");
    assert!(!path.exists(), "no state file survives the delete, admitted flush included");
    assert!(store.snapshot("music:alice").await.is_err(), "the deleted key stays unconfigured");
    let leftovers: Vec<PathBuf> = std::fs::read_dir(path.parent().expect("parent"))
        .expect("users dir")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|candidate| {
            let name = candidate.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
            name.starts_with(&format!("{}.db", super::state_stem("music:alice")))
                || name == format!(".{}.lock", super::state_stem("music:alice"))
        })
        .collect();
    // The delete removes the main file and every sidecar of
    // the key, including anything a racing flush published.
    assert!(leftovers.is_empty(), "no alice state or sidecar remains: {leftovers:?}");
}

#[tokio::test]
async fn admitted_flush_publishes_before_the_delete_unlinks() {
    let dir = TempDir::new().expect("temp dir");
    let store = Arc::new(test_store(dir.path()));
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:alice").await.expect("first flush");
    store
        .update("music:alice", |data| {
            data.set_starred("song-2".to_string(), 200);
            Ok(())
        })
        .await
        .expect("second commit");
    let path = user_file(dir.path(), "music:alice");
    assert!(path.exists(), "the first flush wrote the file");

    // Park an admitted flush after its retired check, with the
    // write lock held and the atomic write still pending. The
    // delete the endpoint runs after the sync must wait for the
    // lock, then unlink the file the flush publishes.
    let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeAtomicWrite);
    let flush_store = Arc::clone(&store);
    let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
    for _ in 0..5000 {
        if hold.entered_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(hold.entered_count(), 1, "the flush parks before the atomic write");
    store.seed_accounts_for_test(&[("bob", Some("bob"))]);
    let delete_store = Arc::clone(&store);
    let delete = tokio::spawn(async move { delete_store.delete_state_for_key("music:alice").await });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(!delete.is_finished(), "the delete waits for the admitted flush");
    let on_disk = read_state_db(&path);
    assert_eq!(on_disk.version, 1, "the parked flush has not published yet");
    hold.release();
    flush.await.expect("flush task").expect("admitted flush writes");
    delete.await.expect("delete task");
    assert!(!path.exists(), "the delete unlinks the file the admitted flush published");
    assert!(store.snapshot("music:alice").await.is_err(), "the deleted key stays unconfigured");
    let leftovers: Vec<PathBuf> = std::fs::read_dir(path.parent().expect("parent"))
        .expect("users dir")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|candidate| {
            let name = candidate.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
            name.starts_with(&format!("{}.db", super::state_stem("music:alice")))
                || name == format!(".{}.lock", super::state_stem("music:alice"))
        })
        .collect();
    assert!(leftovers.is_empty(), "no alice state or sidecar remains: {leftovers:?}");
}

#[tokio::test]
async fn reactivated_key_loads_only_after_the_retired_writer_flushes() {
    let dir = TempDir::new().expect("temp dir");
    let store = Arc::new(test_store(dir.path()));
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:alice").await.expect("first flush");
    store
        .update("music:alice", |data| {
            data.set_starred("song-2".to_string(), 200);
            Ok(())
        })
        .await
        .expect("second commit");

    // Park an admitted flush after its retired check, then run
    // two reloads: the first removes the key, the second adds
    // the same music id back. The load of the reactivated key
    // must wait for the retired writer like the delete does.
    let hold = store.arm_test_hold("music:alice", super::TestGatePoint::BeforeAtomicWrite);
    let flush_store = Arc::clone(&store);
    let flush = tokio::spawn(async move { flush_store.flush_user("music:alice").await });
    for _ in 0..5000 {
        if hold.entered_count() >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    assert_eq!(hold.entered_count(), 1, "the flush parks before the atomic write");
    store.seed_accounts_for_test(&[("bob", Some("bob"))]);
    store.seed_accounts_for_test(&[("alice", Some("alice"))]);
    let load_store = Arc::clone(&store);
    let load = tokio::spawn(async move { load_store.snapshot("music:alice").await });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(!load.is_finished(), "the reactivated key waits for the retired writer");
    hold.release();
    flush.await.expect("flush task").expect("admitted flush writes");
    let loaded = load.await.expect("load task").expect("reactivated key loads");
    assert_eq!(loaded.version, 2, "the load sees the flushed version");
    assert_eq!(loaded.starred.get("song-2"), Some(&200), "the load sees the flushed star");
}
