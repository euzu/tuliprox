use super::*;

#[test]
fn now_playing_update_prunes_expired_entries() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let entry = |client: &str, expires_at_ms: i64| NowPlayingEntry {
        key: "music:alice".to_string(),
        username: "alice".to_string(),
        track_id: "song-1".to_string(),
        client: client.to_string(),
        from_web: false,
        player_id: 0,
        started_ms: 1000,
        expires_at_ms,
        epoch: store.epoch("music:alice"),
        report_seq: 0,
    };
    store.set_now_playing(entry("phone", 1));
    store.set_now_playing(entry("desktop", 4_000_000_000_000));
    let entries = store.now_playing_entries();
    assert_eq!(entries.len(), 1, "expired entry pruned on update");
    assert_eq!(entries[0].client, "desktop");
}

#[test]
fn now_playing_replaces_the_same_user_and_client_only() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let entry = |track: &str, client: &str| NowPlayingEntry {
        key: "music:alice".to_string(),
        username: "alice".to_string(),
        track_id: track.to_string(),
        client: client.to_string(),
        from_web: false,
        player_id: 0,
        started_ms: 1000,
        expires_at_ms: 4_000_000_000_000,
        epoch: store.epoch("music:alice"),
        report_seq: 0,
    };
    store.set_now_playing(entry("song-1", "phone"));
    store.set_now_playing(entry("song-2", "phone"));
    store.set_now_playing(entry("song-3", "desktop"));
    let entries = store.now_playing_entries();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].track_id, "song-2");
    assert_eq!(entries[1].track_id, "song-3");

    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    store.set_scrobble_hook(Some(Arc::new(RecordingHook { events: Arc::clone(&events) })));
    store.fire_scrobble(&ScrobbleEvent {
        key: "music:alice".to_string(),
        username: "alice".to_string(),
        track_id: "song-2".to_string(),
        played_at_ms: 42,
        submission: true,
        epoch: 0,
    });
    let recorded = events.lock().expect("hook lock").clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].played_at_ms, 42);
    assert!(recorded[0].submission);
}

#[test]
fn now_playing_caps_per_user_and_total() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let extra_users: Vec<String> = (0..10).map(|index| format!("user-{index}")).collect();
    let mut accounts: Vec<(&str, Option<&str>)> = vec![("alice", Some("alice")), ("bob", Some("bob"))];
    accounts.extend(extra_users.iter().map(|name| (name.as_str(), Some(name.as_str()))));
    store.seed_accounts_for_test(&accounts);
    let entry = |username: &str, client: &str| {
        let key = format!("music:{username}");
        NowPlayingEntry {
            key: key.clone(),
            username: username.to_string(),
            track_id: "song-1".to_string(),
            client: client.to_string(),
            from_web: false,
            player_id: 0,
            started_ms: 1000,
            expires_at_ms: 4_000_000_000_000,
            epoch: store.epoch(&key),
            report_seq: 0,
        }
    };
    for index in 0..150 {
        store.set_now_playing(entry("alice", &format!("client-{index}")));
    }
    let entries = store.now_playing_entries();
    assert_eq!(entries.iter().filter(|item| item.username == "alice").count(), 100, "per-user cap");
    for user_index in 0..9 {
        for index in 0..100 {
            store.set_now_playing(entry(&format!("user-{user_index}"), &format!("client-{index}")));
        }
    }
    let entries = store.now_playing_entries();
    assert_eq!(entries.len(), 1000, "total cap");
    store.set_now_playing(entry("user-9", "client-0"));
    let entries = store.now_playing_entries();
    assert_eq!(entries.len(), 1000, "total cap holds on insert past it");
    assert_eq!(entries.iter().filter(|item| item.username == "user-9").count(), 1);
    assert!(
        !entries.iter().any(|item| item.username == "alice" && item.client == "client-50"),
        "oldest entry evicted first"
    );
}

#[tokio::test]
async fn now_playing_insert_with_a_stale_epoch_is_dropped() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let entry = |epoch: u64| NowPlayingEntry {
        key: "music:alice".to_string(),
        username: "alice".to_string(),
        track_id: "song-1".to_string(),
        client: "phone".to_string(),
        from_web: false,
        player_id: 0,
        started_ms: 1000,
        expires_at_ms: 4_000_000_000_000,
        epoch,
        report_seq: 0,
    };
    let predecessor_epoch = store.epoch("music:alice");
    store.set_now_playing(entry(predecessor_epoch));
    assert_eq!(store.now_playing_entries().len(), 1, "entry of the current epoch lands");
    store.seed_accounts_for_test(&[("bob", Some("bob"))]);
    store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
    assert!(store.now_playing_entries().is_empty(), "removal drops the entries");
    assert_ne!(store.epoch("music:alice"), predecessor_epoch, "recreation assigns a fresh incarnation");
    store.set_now_playing(entry(predecessor_epoch));
    assert!(store.now_playing_entries().is_empty(), "insert of the old incarnation is dropped");
    store.set_now_playing(entry(store.epoch("music:alice")));
    assert_eq!(store.now_playing_entries().len(), 1, "entry of the new epoch lands");
}

#[test]
fn now_playing_superseded_report_is_not_current() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let entry = |track: &str, epoch: u64, from_web: bool| NowPlayingEntry {
        key: "music:alice".to_string(),
        username: "alice".to_string(),
        track_id: track.to_string(),
        client: "phone".to_string(),
        from_web,
        player_id: 0,
        started_ms: 1000,
        expires_at_ms: 4_000_000_000_000,
        epoch,
        report_seq: 0,
    };
    let epoch = store.epoch("music:alice");
    let first = store.set_now_playing(entry("song-1", epoch, false));
    assert_eq!(first, 1, "the first accepted report takes sequence one");
    assert!(store.now_playing_is_current("music:alice", false, "phone", first), "the only report is current");
    let second = store.set_now_playing(entry("song-2", epoch, false));
    assert_eq!(second, 2, "the replacement report takes the next sequence");
    assert!(!store.now_playing_is_current("music:alice", false, "phone", first), "the replaced report is superseded");
    assert!(store.now_playing_is_current("music:alice", false, "phone", second), "the replacement report is current");
    assert!(!store.now_playing_is_current("music:alice", false, "desktop", second), "another client does not match");
    assert!(
        !store.now_playing_is_current("music:alice", true, "phone", second),
        "the Web origin does not match a REST row"
    );
    assert!(!store.now_playing_is_current("music:alice", false, "phone", 0), "an unassigned report never forwards");
    let web = store.set_now_playing(entry("song-3", epoch, true));
    assert_eq!(web, 3, "a Web report of the same client name takes the next sequence");
    assert!(store.now_playing_is_current("music:alice", true, "phone", web), "the Web report is current in its origin");
    assert!(
        store.now_playing_is_current("music:alice", false, "phone", second),
        "the Web report leaves the REST row current"
    );
    assert_eq!(store.now_playing_entries().len(), 2, "both origins keep a row for the same client name");
    let dropped = store.set_now_playing(entry("song-4", epoch + 99, false));
    assert_eq!(dropped, 0, "a stale-epoch report is dropped at insert");
    assert!(!store.now_playing_is_current("music:alice", false, "phone", dropped));
    assert!(store.now_playing_is_current("music:alice", false, "phone", second), "the dropped report replaces nothing");
}

#[test]
fn web_playback_attempts_bind_submissions_and_refresh_on_resume() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let key = "music:alice";
    assert_eq!(store.register_web_playback(key, "song-1", Some("tab-a"), Some(100), 10_000), "tab-a");
    assert_eq!(store.register_web_playback(key, "song-2", Some("tab-b"), Some(100), 11_000), "tab-b");
    assert_eq!(
        store.admit_web_play_report_with_claim(key, "song-1", true, Some("tab-a"), 20_000).0,
        WebPlayAdmission::Admitted,
        "tab A counts after tab B"
    );
    assert_eq!(
        store.admit_web_play_report_with_claim(key, "song-1", true, Some("tab-b"), 20_000).0,
        WebPlayAdmission::Dropped,
        "tab B cannot count tab A track"
    );
    assert_eq!(
        store.admit_web_play_report_with_claim(key, "song-1", true, Some("unknown"), 20_000).0,
        WebPlayAdmission::Dropped
    );
    let minted = store.register_web_playback(key, "song-3", None, Some(100), 21_000);
    assert!(minted.starts_with("web-"), "an unset id gets minted: {minted}");
    assert_eq!(
        store.admit_web_play_report_with_claim(key, "song-3", true, Some(&minted), 22_000).0,
        WebPlayAdmission::Admitted
    );
    let overlong = "x".repeat(super::MAX_PLAYBACK_ID_CHARS + 1);
    let reminted = store.register_web_playback(key, "song-4", Some(&overlong), Some(100), 23_000);
    assert_ne!(reminted, overlong, "an overlong id gets minted instead");
    store.register_web_playback(key, "song-1", Some("tab-a"), Some(100), 200_000);
    assert_eq!(
        store.admit_web_play_report_with_claim(key, "song-1", true, Some("tab-a"), 200_000).0,
        WebPlayAdmission::Admitted,
        "resume refresh re-evidences"
    );
    for index in 0..super::MAX_WEB_PLAYBACKS_PER_USER + 2 {
        store.register_web_playback(
            key,
            &format!("filler-{index}"),
            Some(&format!("fill-{index}")),
            Some(10_000),
            300_000,
        );
    }
    assert_eq!(
        store.admit_web_play_report_with_claim(key, "song-1", true, Some("tab-a"), 301_000).0,
        WebPlayAdmission::Dropped,
        "the oldest attempt is evicted past the cap"
    );
}

#[test]
fn minted_playback_id_never_replaces_a_live_attempt() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let key = "music:alice";
    assert_eq!(store.register_web_playback(key, "song-1", Some("web-1"), Some(100), 10_000), "web-1");
    let minted = store.register_web_playback(key, "song-2", None, Some(100), 11_000);
    assert_ne!(minted, "web-1", "a minted id skips the live client id");
    let (admission, web_claim) = store.admit_web_play_report_with_claim(key, "song-1", true, Some("web-1"), 12_000);
    assert_eq!(admission, WebPlayAdmission::Admitted, "the first attempt still counts");
    assert_ne!(web_claim, 0, "admission holds a claim token");
    store.confirm_web_playback_recorded(key, "song-1", Some("web-1"), web_claim);
    assert_eq!(
        store.admit_web_play_report_with_claim(key, "song-2", true, Some(&minted), 12_000).0,
        WebPlayAdmission::Admitted,
        "the minted attempt counts"
    );
    assert_eq!(
        store.register_web_playback(key, "song-1", Some("web-1"), Some(100), 13_000),
        "web-1",
        "an explicit refresh reuses its id"
    );
    assert_eq!(
        store.admit_web_play_report_with_claim(key, "song-1", true, Some("web-1"), 14_000).0,
        WebPlayAdmission::AlreadyRecorded,
        "a refresh keeps the consumed attempt consumed"
    );
}

#[test]
fn recorded_playback_attempts_consume_until_they_expire() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let key = "music:alice";
    store.register_web_playback(key, "song-1", Some("tab-a"), Some(100), 10_000);
    let (admission, claim_alpha) = store.admit_web_play_report_with_claim(key, "song-1", true, Some("tab-a"), 20_000);
    assert_eq!(admission, WebPlayAdmission::Admitted);
    // A duplicate while the first submission is in flight drops
    // and spends no budget; its retry after landing answers
    // already recorded.
    assert_eq!(
        store.admit_web_play_report_with_claim(key, "song-1", true, Some("tab-a"), 20_500).0,
        WebPlayAdmission::Dropped,
        "a concurrent duplicate drops"
    );
    assert_ne!(claim_alpha, 0, "admission holds a claim token");
    store.confirm_web_playback_recorded(key, "song-1", Some("tab-a"), claim_alpha);
    for index in 0..super::MAX_WEB_REPORTS_PER_MINUTE {
        let now_ms = 21_000 + i64::try_from(index).expect("loop index fits");
        assert_eq!(
            store.admit_web_play_report_with_claim(key, "song-1", true, Some("tab-a"), now_ms).0,
            WebPlayAdmission::AlreadyRecorded,
            "retries answer already recorded past the budget"
        );
    }
    assert_eq!(
        store.admit_web_play_report_with_claim(key, "song-2", true, Some("tab-a"), 22_000).0,
        WebPlayAdmission::Dropped,
        "the consumed attempt stays bound to its track"
    );
    // A failed submission releases its claim and counts on retry.
    store.register_web_playback(key, "song-2", Some("tab-b"), Some(100), 23_000);
    let (admission, claim_beta) = store.admit_web_play_report_with_claim(key, "song-2", true, Some("tab-b"), 24_000);
    assert_eq!(admission, WebPlayAdmission::Admitted);
    assert_ne!(claim_beta, 0, "admission holds a claim token");
    store.release_web_playback_recording(key, "song-2", Some("tab-b"), claim_beta);
    let (admission, claim_retry) = store.admit_web_play_report_with_claim(key, "song-2", true, Some("tab-b"), 25_000);
    assert_eq!(admission, WebPlayAdmission::Admitted, "a released claim counts on retry");
    assert_ne!(claim_retry, 0, "the retry holds a fresh claim token");
    assert_ne!(claim_retry, claim_beta, "each claim takes a new token");
    store.confirm_web_playback_recorded(key, "song-2", Some("tab-b"), claim_retry);
    // A refresh of the same track keeps the consumption.
    store.register_web_playback(key, "song-2", Some("tab-b"), Some(100), 26_000);
    assert_eq!(
        store.admit_web_play_report_with_claim(key, "song-2", true, Some("tab-b"), 27_000).0,
        WebPlayAdmission::AlreadyRecorded,
        "a resume refresh does not free a consumed attempt"
    );
    // tab-a expires at 170_000 (10_000 + 100s + 60s slack).
    assert_eq!(
        store.admit_web_play_report_with_claim(key, "song-1", true, Some("tab-a"), 170_000).0,
        WebPlayAdmission::Dropped,
        "after expiry the attempt must register again"
    );
    store.register_web_playback(key, "song-1", Some("tab-a"), Some(100), 171_000);
    assert_eq!(
        store.admit_web_play_report_with_claim(key, "song-3", true, Some("tab-a"), 172_000).0,
        WebPlayAdmission::Dropped,
        "a fresh attempt binds to its new track"
    );
}

#[test]
fn only_the_exact_claim_token_releases_or_confirms_a_claim() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let key = "music:alice";
    store.register_web_playback(key, "song-1", Some("tok-1"), Some(100), 10_000);
    let (admission, claim) = store.admit_web_play_report_with_claim(key, "song-1", true, Some("tok-1"), 11_000);
    assert_eq!(admission, WebPlayAdmission::Admitted);
    assert_ne!(claim, 0, "admission holds a claim token");
    store.release_web_playback_recording(key, "song-1", Some("tok-1"), claim + 1);
    assert_eq!(
        store.admit_web_play_report_with_claim(key, "song-1", true, Some("tok-1"), 11_500).0,
        WebPlayAdmission::Dropped,
        "a wrong-token release keeps the claim held"
    );
    store.confirm_web_playback_recorded(key, "song-1", Some("tok-1"), claim + 1);
    assert_eq!(
        store.admit_web_play_report_with_claim(key, "song-1", true, Some("tok-1"), 11_750).0,
        WebPlayAdmission::Dropped,
        "a wrong-token confirm records nothing"
    );
    store.release_web_playback_recording(key, "song-1", Some("tok-1"), claim);
    assert_eq!(
        store.admit_web_play_report_with_claim(key, "song-1", true, Some("tok-1"), 12_000).0,
        WebPlayAdmission::Admitted,
        "the exact token releases for the retry"
    );
}

#[test]
fn unnamed_admission_stays_tokenless() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let key = "music:alice";
    let (admission, token) = store.admit_web_play_report_with_claim(key, "song-1", false, None, 10_000);
    assert_eq!(admission, WebPlayAdmission::Admitted);
    assert_eq!(token, 0, "an unnamed now-playing report carries no claim token");
    let (admission, token) = store.admit_web_play_report_with_claim(key, "song-1", true, None, 11_000);
    assert_eq!(admission, WebPlayAdmission::Dropped, "an unnamed submission without evidence drops");
    assert_eq!(token, 0, "a dropped unnamed report carries no claim token");
    let (admission, token) = store.admit_web_play_report_with_claim(key, "song-1", true, Some("unknown"), 12_000);
    assert_eq!(admission, WebPlayAdmission::Dropped);
    assert_eq!(token, 0, "a dropped named report carries no claim token");
}

#[test]
fn live_playback_id_registration_for_another_track_is_rejected() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let key = "music:alice";
    assert_eq!(store.register_web_playback(key, "song-1", Some("tab-x"), Some(100), 10_000), "tab-x");
    assert_eq!(
        store.register_web_playback(key, "song-2", Some("tab-x"), Some(100), 11_000),
        "",
        "a live id stays bound to its track"
    );
    assert_eq!(
        store.admit_web_play_report_with_claim(key, "song-1", true, Some("tab-x"), 12_000).0,
        WebPlayAdmission::Admitted,
        "the original binding still counts"
    );
    assert_eq!(
        store.admit_web_play_report_with_claim(key, "song-2", true, Some("tab-x"), 12_000).0,
        WebPlayAdmission::Dropped,
        "the other track never claimed the id"
    );
}

#[test]
fn web_report_budget_ignores_a_wall_clock_jump() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let key = "music:alice";
    for _ in 0..super::MAX_WEB_REPORTS_PER_MINUTE {
        assert_eq!(store.admit_web_play_report_with_claim(key, "song-1", false, None, 0).0, WebPlayAdmission::Admitted);
    }
    assert_eq!(
        store.admit_web_play_report_with_claim(key, "song-1", false, None, 10_000_000_000).0,
        WebPlayAdmission::Dropped,
        "a wall clock jump does not refill the spent budget"
    );
}

#[test]
fn web_report_budget_spending_stops_at_the_limit() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    for _ in 0..super::MAX_WEB_REPORTS_PER_MINUTE {
        assert!(store.spend_web_report_budget("music:alice"), "each report within the limit spends");
    }
    assert!(!store.spend_web_report_budget("music:alice"), "the budget is spent at the limit");
    assert!(store.spend_web_report_budget("music:bob"), "another key keeps its own budget");
}

#[test]
fn minted_playback_ids_do_not_repeat_after_restart() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let first = store.register_web_playback("music:alice", "song-1", None, Some(100), 10_000);
    assert!(first.starts_with("web-"), "an unset id gets minted: {first}");
    let reopened = test_store(dir.path());
    let second = reopened.register_web_playback("music:alice", "song-1", None, Some(100), 20_000);
    assert_ne!(first, second, "a restarted process mints a fresh id instead of repeating the first one");
    assert_eq!(
        reopened.register_web_playback("music:alice", "song-1", Some(&second), Some(100), 21_000),
        second,
        "refreshing an attempt keeps its minted id"
    );
}

#[test]
fn rest_recorded_playback_id_does_not_answer_the_web_receipt() {
    let mut data = UserStateData::default();
    data.record_recent_play_with_playback_source("song-1", 5_000, "pb-rest", false);
    assert!(
        !data.recorded_playback_in("song-1", "pb-rest"),
        "a play recorded outside the Web adapter never satisfies the Web receipt lookup"
    );
    data.record_recent_play_with_playback("song-1", 6_000, "pb-rest");
    assert!(
        data.recorded_playback_in("song-1", "pb-rest"),
        "the same id recorded through the Web adapter answers the receipt"
    );
}

#[tokio::test]
async fn recorded_playback_id_survives_restart_and_evidence_expiry() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.record_recent_play_with_playback("song-1", 5_000, "pb-1");
            data.record_recent_play("song-2", 6_000);
            Ok(())
        })
        .await
        .expect("record commit");
    store.flush_user("music:alice").await.expect("flush");
    let reopened = test_store(dir.path());
    assert!(
        reopened
            .has_recorded_web_playback("music:alice", reopened.epoch("music:alice"), "song-1", "pb-1")
            .await
            .expect("dedup lookup"),
        "the recorded id answers recorded after a restart"
    );
    assert!(
        !reopened
            .has_recorded_web_playback("music:alice", reopened.epoch("music:alice"), "song-2", "pb-1")
            .await
            .expect("dedup lookup"),
        "the id stays bound to its track"
    );
    assert!(
        !reopened
            .has_recorded_web_playback("music:alice", reopened.epoch("music:alice"), "song-1", "pb-other")
            .await
            .expect("dedup lookup"),
        "an unknown id is not recorded"
    );
    let loaded = reopened.snapshot("music:alice").await.expect("snapshot");
    assert_eq!(loaded.recent_playback_ids, vec!["pb-1".to_string(), String::new()]);
    assert_eq!(loaded.recent_playback_from_web, vec![true, false], "the stored source survives the restart");
}

#[tokio::test]
async fn recorded_playback_receipt_answers_only_for_the_captured_incarnation() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.record_recent_play_with_playback("song-1", 5_000, "pb-1");
            Ok(())
        })
        .await
        .expect("record commit");
    store.flush_user("music:alice").await.expect("flush");
    let captured_epoch = store.epoch("music:alice");
    assert!(
        store
            .has_recorded_web_playback("music:alice", captured_epoch, "song-1", "pb-1")
            .await
            .expect("dedup lookup at the captured epoch"),
        "the captured incarnation answers the receipt"
    );
    store.seed_accounts_for_test(&[("bob", Some("bob"))]);
    assert!(
        !store
            .has_recorded_web_playback("music:alice", captured_epoch, "song-1", "pb-1")
            .await
            .expect("dedup lookup while removed"),
        "a removed account answers no receipt"
    );
    store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
    let recreated_epoch = store.epoch("music:alice");
    assert_ne!(recreated_epoch, captured_epoch, "recreation assigns a fresh incarnation");
    assert!(
        !store
            .has_recorded_web_playback("music:alice", captured_epoch, "song-1", "pb-1")
            .await
            .expect("dedup lookup at the stale epoch"),
        "a stale incarnation never answers the receipt for the recreated key"
    );
    assert!(
        store
            .has_recorded_web_playback("music:alice", recreated_epoch, "song-1", "pb-1")
            .await
            .expect("dedup lookup at the recreated epoch"),
        "the recreated incarnation answers from the same stored history"
    );
}
