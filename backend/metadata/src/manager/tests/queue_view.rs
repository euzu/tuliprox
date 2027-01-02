use super::{
    create_test_worker, load_metadata_retry_states_from_disk, persist_metadata_retry_state_to_disk,
    persist_queue_ignores_to_disk, stream_key_digest, InputWorkerContext, MetadataUpdateManager,
    MetadataUpdateRuntimeSettings, PendingTask, QueueActionResult, QueueEntryId, QueueEntryKey, QueueFilter,
    QueuePageRequest, QueueRegexTarget, QueueTaskKind, RetryDomain, RetryState, ScopedTaskKey, SubmitTaskResult,
    TaskKey, TaskRetryState,
};
use crate::manager::queue_view::{persist_queue_ignore_to_disk, QueuePauseGate, QueueStatsState};
use dashmap::{mapref::entry::Entry, DashMap};
use shared::model::{PlaylistItemType, VirtualId, XtreamCluster, XtreamPlaylistItem};
use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tempfile::tempdir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tuliprox_core::model::{ProviderIdType, ResolveReason, ResolveReasonSet, UpdateTask};

fn vod_task(id: u32, reason: ResolveReasonSet) -> UpdateTask {
    UpdateTask::ResolveVod { id: ProviderIdType::Id(id), reason, delay: 0, source_last_modified: None }
}

fn stream_task(unique_id: &str, url: &str) -> UpdateTask {
    UpdateTask::ProbeStream {
        probe_scope: Arc::from("portal"),
        unique_id: unique_id.to_string(),
        url: url.to_string(),
        item_type: PlaylistItemType::Video,
        reason: ResolveReason::MissingDetails.into(),
        delay: 0,
    }
}

/// Inserts one pending entry without spawning a worker, and returns its id.
fn insert_pending(
    manager: &MetadataUpdateManager,
    input_name: &str,
    task: UpdateTask,
    generation: u64,
) -> QueueEntryId {
    let input: Arc<str> = Arc::from(input_name);
    let key = TaskKey::from_task(&task);
    let ctx = match manager.workers.entry(Arc::clone(&input)) {
        Entry::Occupied(entry) => entry.get().clone(),
        Entry::Vacant(entry) => {
            let (tx, rx) = mpsc::channel::<TaskKey>(16);
            drop(rx);
            let ctx = InputWorkerContext {
                worker_id: 999,
                sender: tx,
                pending_tasks: Arc::new(DashMap::new()),
                pending_task_count: Arc::new(AtomicUsize::new(0)),
            };
            entry.insert(ctx.clone());
            ctx
        }
    };
    let pending = PendingTask::new(task, generation);
    ctx.pending_tasks.insert(key.clone(), pending);
    ctx.pending_task_count.fetch_add(1, Ordering::Relaxed);
    QueueEntryId { input_name: input, key: QueueEntryKey::Key(key), generation }
}

fn concrete_key(id: &QueueEntryId) -> TaskKey {
    match &id.key {
        QueueEntryKey::Key(task_key) => task_key.clone(),
        QueueEntryKey::StreamDigest(_) => panic!("test helper needs a concrete key"),
    }
}

fn set_enqueued_at(manager: &MetadataUpdateManager, id: &QueueEntryId, ts: i64) {
    let task_key = concrete_key(id);
    manager
        .workers
        .get(id.input_name.as_ref())
        .expect("worker context exists")
        .pending_tasks
        .get(&task_key)
        .expect("pending entry exists")
        .enqueued_at
        .store(ts, Ordering::Relaxed);
}

fn pending_count(manager: &MetadataUpdateManager, input_name: &str) -> usize {
    manager.workers.get(input_name).map_or(0, |ctx| ctx.pending_task_count.load(Ordering::Relaxed))
}

fn long_idle_settings() -> MetadataUpdateRuntimeSettings {
    MetadataUpdateRuntimeSettings { worker_idle_timeout_secs: 3600, ..Default::default() }
}

fn pending_with(entries: &[(UpdateTask, u64)]) -> Arc<DashMap<TaskKey, PendingTask>> {
    let pending: Arc<DashMap<TaskKey, PendingTask>> = Arc::new(DashMap::new());
    for (task, generation) in entries {
        pending.insert(TaskKey::from_task(task), PendingTask::new(task.clone(), *generation));
    }
    pending
}

#[tokio::test(start_paused = true)]
async fn pause_parks_task_and_resume_promotes_it() {
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));

    // Global pause blocks a resolve task; resume releases it.
    let task = vod_task(7, ResolveReason::Info.into());
    let (tx, rx) = mpsc::channel::<TaskKey>(8);
    let mut worker =
        create_test_worker("input_a", tx, rx, pending_with(&[(task.clone(), 3)]), Arc::new(AtomicUsize::new(1)));
    worker.queue_pause = Arc::clone(&manager.queue_pause);
    manager.pause_queue_global();
    assert_eq!(
        manager.queue_pause_state(),
        super::QueuePauseView { global_paused: true, paused_kinds: vec![], paused_inputs: vec![] }
    );
    let key = TaskKey::Vod(7);
    assert_eq!(worker.gate_parked_task(&key, 3, &task), QueuePauseGate::Parked);
    assert_eq!(worker.parked.iter().collect::<Vec<_>>(), vec![&key], "paused key waits in the parked deque");
    let settings = long_idle_settings();
    let handle = tokio::spawn(async move { worker.wait_for_runnable_task(&settings).await });
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::task::yield_now().await;
    assert!(!handle.is_finished(), "global pause blocks the worker wait");
    manager.resume_queue_global();
    let waited = handle.await.expect("worker wait should complete");
    assert_eq!(waited.map(|(key, _task, generation)| (key, generation)), Some((TaskKey::Vod(7), 3)));
}

#[test]
fn queue_kind_splits_probe_stream_by_item_type() {
    assert_eq!(QueueTaskKind::for_task(&vod_task(1, ResolveReasonSet::default())), QueueTaskKind::ResolveVod);
    assert_eq!(QueueTaskKind::for_task(&stream_task("s1", "http://x/1.ts")), QueueTaskKind::ProbeVod);
    let series_stream = UpdateTask::ProbeStream {
        probe_scope: Arc::from("portal"),
        unique_id: "s2".to_string(),
        url: "http://x/2.ts".to_string(),
        item_type: PlaylistItemType::SeriesInfo,
        reason: ResolveReasonSet::default(),
        delay: 0,
    };
    assert_eq!(QueueTaskKind::for_task(&series_stream), QueueTaskKind::ProbeSeries);
}

#[test]
fn type_and_input_pauses_park_only_matching_work() {
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    let make_worker = |input: &'static str, task: UpdateTask| {
        let (tx, rx) = mpsc::channel::<TaskKey>(8);
        let key = TaskKey::from_task(&task);
        let mut worker =
            create_test_worker(input, tx, rx, pending_with(&[(task.clone(), 5)]), Arc::new(AtomicUsize::new(1)));
        worker.queue_pause = Arc::clone(&manager.queue_pause);
        (worker, key, task)
    };

    // A probe-VOD pause does not block a resolve task.
    manager.pause_queue_type(QueueTaskKind::ProbeVod);
    let (mut resolve_worker, resolve_key, resolve_task) =
        make_worker("input_a", vod_task(7, ResolveReason::Info.into()));
    assert_eq!(resolve_worker.gate_parked_task(&resolve_key, 5, &resolve_task), QueuePauseGate::Run);

    // The same pause parks a probe-stream task; resuming the kind promotes it.
    let (mut probe_worker, probe_key, probe_task) = make_worker("input_a", stream_task("s1", "http://x/1.ts"));
    assert_eq!(probe_worker.gate_parked_task(&probe_key, 5, &probe_task), QueuePauseGate::Parked);
    assert!(probe_worker.take_runnable_parked_task().is_none(), "probe-VOD pause blocks probe-stream work");
    manager.resume_queue_type(QueueTaskKind::ProbeVod);
    assert_eq!(
        probe_worker.take_runnable_parked_task().map(|(key, _task, generation)| (key, generation)),
        Some((probe_key, 5))
    );

    // An input pause for another input does not block this input.
    manager.pause_queue_input("input_b");
    let (mut other_worker, other_key, other_task) = make_worker("input_a", vod_task(8, ResolveReason::Info.into()));
    assert_eq!(other_worker.gate_parked_task(&other_key, 5, &other_task), QueuePauseGate::Run);

    // Pausing this input parks its work; resuming promotes it.
    manager.pause_queue_input("input_a");
    let (mut own_worker, own_key, own_task) = make_worker("input_a", vod_task(9, ResolveReason::Info.into()));
    assert_eq!(own_worker.gate_parked_task(&own_key, 5, &own_task), QueuePauseGate::Parked);
    assert!(own_worker.take_runnable_parked_task().is_none(), "input pause blocks its own worker");
    manager.resume_queue_input("input_a");
    assert_eq!(
        own_worker.take_runnable_parked_task().map(|(key, _task, generation)| (key, generation)),
        Some((own_key, 5))
    );
}

#[tokio::test]
async fn enqueue_continues_while_globally_paused() {
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    manager.pause_queue_global();

    manager.queue_task(Arc::from("input_paused"), vod_task(11, ResolveReason::Info.into())).await;

    let stats = manager.queue_stats();
    assert_eq!(stats.pending_total, 1);
    assert!(stats.pause.global_paused);
    assert_eq!(stats.pending_by_kind, vec![(QueueTaskKind::ResolveVod, 1)]);
    manager.shutdown();
}

#[tokio::test]
async fn merge_keeps_oldest_enqueued_at() {
    let (tx, _rx) = mpsc::channel::<TaskKey>(8);
    let pending_tasks: Arc<DashMap<TaskKey, PendingTask>> = Arc::new(DashMap::new());
    let pending_task_count = Arc::new(AtomicUsize::new(0));
    let generation_counter = AtomicU64::new(1);

    let first = MetadataUpdateManager::submit_task(
        tx.clone(),
        Arc::clone(&pending_tasks),
        Arc::clone(&pending_task_count),
        "input_merge",
        16,
        &generation_counter,
        vod_task(21, ResolveReason::Info.into()),
    )
    .await;
    assert_eq!(first, SubmitTaskResult::QueuedOrMerged);

    let key = TaskKey::Vod(21);
    pending_tasks.get(&key).expect("entry inserted").enqueued_at.store(1_600_000_000, Ordering::Relaxed);

    let second = MetadataUpdateManager::submit_task(
        tx,
        Arc::clone(&pending_tasks),
        pending_task_count,
        "input_merge",
        16,
        &generation_counter,
        vod_task(21, ResolveReason::Tmdb.into()),
    )
    .await;
    assert_eq!(second, SubmitTaskResult::QueuedOrMerged);

    let entry = pending_tasks.get(&key).expect("entry kept after merge");
    assert_eq!(entry.enqueued_at.load(Ordering::Relaxed), 1_600_000_000);
    assert_eq!(entry.generation.load(Ordering::Relaxed), 2);
    assert_eq!(pending_tasks.len(), 1);
}

#[test]
fn delete_skips_stale_generation_and_missing_entries() {
    let manager = MetadataUpdateManager::new(CancellationToken::new());
    let valid = insert_pending(&manager, "input_del", vod_task(31, ResolveReason::Info.into()), 5);
    let stale = QueueEntryId { generation: 4, ..valid.clone() };
    let missing_input = QueueEntryId { input_name: Arc::from("input_gone"), ..valid.clone() };
    let missing_key = QueueEntryId { key: QueueEntryKey::Key(TaskKey::Vod(99)), ..valid.clone() };

    let result = manager.delete_queue_entries(&[stale, valid.clone(), missing_input, missing_key]);
    assert_eq!(result, QueueActionResult { matched: 1, skipped: 3 });
    assert_eq!(pending_count(&manager, "input_del"), 0);

    // The in-flight entry is gone, so a repeated delete skips as well.
    let again = manager.delete_queue_entries(&[valid]);
    assert_eq!(again, QueueActionResult { matched: 0, skipped: 1 });
    assert_eq!(pending_count(&manager, "input_del"), 0);
}

#[test]
fn count_deduplicates_duplicate_entries_like_delete() {
    let manager = MetadataUpdateManager::new(CancellationToken::new());
    let valid = insert_pending(&manager, "input_count", vod_task(32, ResolveReason::Info.into()), 5);
    let stale = QueueEntryId { generation: 4, ..valid.clone() };

    // Two copies of one entry count once, and delete removes it once.
    assert_eq!(manager.count_queue_entries(&[valid.clone(), valid.clone(), stale]), 1);
    let deleted = manager.delete_queue_entries(&[valid.clone(), valid]);
    assert_eq!(deleted, QueueActionResult { matched: 1, skipped: 1 });
    assert_eq!(pending_count(&manager, "input_count"), 0);

    // A stream digest and its concrete key resolve to one entry.
    let url = "http://cdn.example/count-dup.ts";
    let stream = insert_pending(&manager, "input_count_stream", stream_task("", url), 3);
    let digest_id = QueueEntryId {
        input_name: Arc::clone(&stream.input_name),
        key: QueueEntryKey::StreamDigest(stream_key_digest("portal", url)),
        generation: 3,
    };
    assert_eq!(manager.count_queue_entries(&[stream, digest_id]), 1);
}

#[test]
fn stream_key_digest_is_64_hex_and_binds_scope_and_id() {
    let digest = stream_key_digest("portal", "http://user:pass@host/1.ts?token=q");
    assert_eq!(digest.len(), 64);
    assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(digest, stream_key_digest("portal", "http://user:pass@host/1.ts?token=q"));
    assert_ne!(digest, stream_key_digest("http://user:pass@host/1.ts?token=q", "portal"));
    assert_ne!(digest, stream_key_digest("other", "http://user:pass@host/1.ts?token=q"));
    assert_ne!(digest, stream_key_digest("portal", "http://user:pass@host/2.ts?token=q"));
    assert_ne!(stream_key_digest("a", "bc"), stream_key_digest("ab", "c"));
}

#[tokio::test]
async fn delete_and_ignore_by_stream_digest_resolve_the_concrete_key() {
    let manager = MetadataUpdateManager::new(CancellationToken::new());
    let input = "input_stream_digest";
    let url = "http://streamuser9:streampass9@provider9.example/secret9.m3u8?token=querysecret9";
    let task = stream_task("", url);
    let valid = insert_pending(&manager, input, task.clone(), 3);
    assert_eq!(concrete_key(&valid), TaskKey::Stream { scope: Arc::from("portal"), id: Arc::from(url) });
    let digest_id = QueueEntryId {
        input_name: Arc::clone(&valid.input_name),
        key: QueueEntryKey::StreamDigest(stream_key_digest("portal", url)),
        generation: 3,
    };
    let wrong_id = QueueEntryId {
        key: QueueEntryKey::StreamDigest(
            "0000000000000000000000000000000000000000000000000000000000000000".to_string(),
        ),
        ..digest_id.clone()
    };

    let result = manager.delete_queue_entries(std::slice::from_ref(&wrong_id));
    assert_eq!(result, QueueActionResult { matched: 0, skipped: 1 });
    assert_eq!(pending_count(&manager, input), 1);

    let result = manager.ignore_queue_entries(&[wrong_id]).await;
    assert_eq!(result, QueueActionResult { matched: 0, skipped: 1 });
    assert_eq!(pending_count(&manager, input), 1);
    assert!(!manager.should_skip_enqueue_cached(input, &task), "wrong digest suppresses nothing");

    let result = manager.delete_queue_entries(std::slice::from_ref(&digest_id));
    assert_eq!(result, QueueActionResult { matched: 1, skipped: 0 });
    assert_eq!(pending_count(&manager, input), 0);

    let valid = insert_pending(&manager, input, task.clone(), 4);
    let digest_id = QueueEntryId { generation: 4, ..digest_id };
    assert_eq!(valid.generation, 4);
    let result = manager.ignore_queue_entries(&[digest_id]).await;
    assert_eq!(result, QueueActionResult { matched: 1, skipped: 0 });
    assert_eq!(pending_count(&manager, input), 0);
    assert!(manager.should_skip_enqueue_cached(input, &task), "ignore by digest suppresses the concrete key");
}

#[tokio::test]
async fn ignore_suppresses_reenqueue_per_type_and_survives_persisted_reload() {
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    let input = "input_ignore";
    let resolve_task = vod_task(41, ResolveReason::Info.into());
    let probe_task = stream_task("stream_41", "http://cdn.example/41.ts");
    let resolve_id = insert_pending(&manager, input, resolve_task.clone(), 0);
    let probe_id = insert_pending(&manager, input, probe_task.clone(), 0);

    let before_ts = chrono::Utc::now().timestamp();
    let result = manager.ignore_queue_entries(&[resolve_id, probe_id]).await;
    let after_ts = chrono::Utc::now().timestamp();
    assert_eq!(result, QueueActionResult { matched: 2, skipped: 0 });
    assert_eq!(pending_count(&manager, input), 0);

    assert!(manager.should_skip_enqueue_cached(input, &resolve_task), "resolve ignore suppresses re-enqueue");
    assert!(manager.should_skip_enqueue_cached(input, &probe_task), "probe ignore suppresses re-enqueue");
    assert!(
        !manager.should_skip_enqueue_cached(input, &vod_task(42, ResolveReason::Info.into())),
        "a different resolve id still enqueues"
    );
    let other_probe = stream_task("stream_42", "http://cdn.example/42.ts");
    assert!(!manager.should_skip_enqueue_cached(input, &other_probe), "a different probe id still enqueues");

    // The probe suppression carries the probe cooldown (7 days by default).
    let probe_key = ScopedTaskKey::new(Arc::from(input), TaskKey::from_task(&probe_task));
    let probe_until =
        *manager.enqueue_suppressions.get(&(probe_key.clone(), RetryDomain::Probe)).expect("probe suppression stored");
    assert!((before_ts + 604_800..=after_ts + 604_800).contains(&probe_until));

    // Persist both cooldowns like the resolve suppressions, then rebuild a
    // fresh manager from disk state and check the same suppression.
    let dir = tempdir().expect("tempdir should be created");
    let path = dir.path().join("metadata_retry_state.db");
    persist_queue_ignore_to_disk(&path, &TaskKey::Vod(41), RetryDomain::Resolve, before_ts + 3600)
        .expect("resolve ignore should persist");
    persist_queue_ignore_to_disk(
        &path,
        &TaskKey::Stream { scope: Arc::from("portal"), id: Arc::from("stream_41") },
        RetryDomain::Probe,
        before_ts + 604_800,
    )
    .expect("probe ignore should persist");
    let loaded = load_metadata_retry_states_from_disk(&path).expect("ignore state should load");
    let reloaded = MetadataUpdateManager::new(CancellationToken::new());
    reloaded.rebuild_queue_suppressions_for_input(&Arc::from(input), &loaded, before_ts);
    assert!(reloaded.should_skip_enqueue_cached(input, &resolve_task), "resolve ignore survives reload");
    assert!(reloaded.should_skip_enqueue_cached(input, &probe_task), "probe ignore survives reload");
}

#[tokio::test]
async fn ignore_by_filter_suppresses_matching_kind_only() {
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    insert_pending(&manager, "input_f", vod_task(51, ResolveReason::Info.into()), 0);
    insert_pending(&manager, "input_f", stream_task("stream_51", "http://cdn.example/51.ts"), 0);

    let filter = QueueFilter { kind: Some(QueueTaskKind::ProbeVod), ..QueueFilter::default() };
    let result = manager.ignore_queue_by_filter(&filter, &[]).await.expect("ignore by filter should run");
    assert_eq!(result, QueueActionResult { matched: 1, skipped: 0 });
    assert_eq!(pending_count(&manager, "input_f"), 1);
    assert!(manager.should_skip_enqueue_cached("input_f", &stream_task("stream_51", "http://cdn.example/51.ts")));
    assert!(!manager.should_skip_enqueue_cached("input_f", &vod_task(51, ResolveReason::Info.into())));
}

#[tokio::test]
async fn listing_pages_cover_all_matches_with_exact_totals() {
    let manager = MetadataUpdateManager::new(CancellationToken::new());
    let first = insert_pending(&manager, "input_p1", vod_task(61, ResolveReason::Info.into()), 0);
    let second = insert_pending(&manager, "input_p1", vod_task(62, ResolveReason::Tmdb.into()), 0);
    let third = insert_pending(&manager, "input_p2", stream_task("stream_63", "http://cdn.example/63.ts"), 0);
    let expected: HashSet<(Arc<str>, TaskKey)> =
        [&first, &second, &third].into_iter().map(|id| (Arc::clone(&id.input_name), concrete_key(id))).collect();

    let page1 = manager
        .list_queue(&QueueFilter::default(), &QueuePageRequest { page: 1, page_size: 2 })
        .await
        .expect("page 1 should list");
    assert_eq!(page1.total, 3);
    assert_eq!(page1.entries.len(), 2);

    let page2 = manager
        .list_queue(&QueueFilter::default(), &QueuePageRequest { page: 2, page_size: 2 })
        .await
        .expect("page 2 should list");
    assert_eq!(page2.total, 3);
    assert_eq!(page2.entries.len(), 1);

    let page3 = manager
        .list_queue(&QueueFilter::default(), &QueuePageRequest { page: 3, page_size: 2 })
        .await
        .expect("page 3 should list");
    assert_eq!(page3.total, 3);
    assert_eq!(page3.entries.len(), 0);

    let seen: HashSet<(Arc<str>, TaskKey)> = page1
        .entries
        .iter()
        .chain(page2.entries.iter())
        .map(|entry| (Arc::clone(&entry.input_name), entry.task_key.clone().expect("task row has a key")))
        .collect();
    assert_eq!(seen, expected);

    // The TMDB filter keeps only the TMDB-reasoned entry.
    let tmdb = manager
        .list_queue(&QueueFilter { tmdb_only: true, ..QueueFilter::default() }, &QueuePageRequest::default())
        .await
        .expect("tmdb filter should list");
    assert_eq!(tmdb.total, 1);
    assert_eq!(tmdb.entries[0].task_key, Some(TaskKey::Vod(62)));
}

#[tokio::test]
async fn listing_includes_one_sampling_row_per_pending_input() {
    let manager = MetadataUpdateManager::new(CancellationToken::new());
    insert_pending(&manager, "input_s", vod_task(71, ResolveReason::Info.into()), 0);
    manager.sampling_inputs.insert(Arc::from("input_s"), ());

    let all =
        manager.list_queue(&QueueFilter::default(), &QueuePageRequest::default()).await.expect("listing should run");
    assert_eq!(all.total, 2);
    let sampling_rows: Vec<_> = all.entries.iter().filter(|entry| entry.kind == QueueTaskKind::Sampling).collect();
    assert_eq!(sampling_rows.len(), 1);
    assert_eq!(sampling_rows[0].task_key, None);
    assert_eq!(sampling_rows[0].input_name.as_ref(), "input_s");

    let sampling_only = manager
        .list_queue(
            &QueueFilter { kind: Some(QueueTaskKind::Sampling), ..QueueFilter::default() },
            &QueuePageRequest::default(),
        )
        .await
        .expect("sampling filter should list");
    assert_eq!(sampling_only.total, 1);
    assert_eq!(sampling_only.entries.len(), 1);

    let tasks_only = manager
        .list_queue(
            &QueueFilter { kind: Some(QueueTaskKind::ResolveVod), ..QueueFilter::default() },
            &QueuePageRequest::default(),
        )
        .await
        .expect("kind filter should list");
    assert_eq!(tasks_only.total, 1);
    assert_eq!(tasks_only.entries[0].kind, QueueTaskKind::ResolveVod);
}

#[tokio::test]
async fn regex_on_input_matches_and_url_text_never_matches() {
    let manager = MetadataUpdateManager::new(CancellationToken::new());
    insert_pending(&manager, "movies_portal", vod_task(81, ResolveReason::Info.into()), 0);
    insert_pending(&manager, "live_portal", stream_task("stream_82", "http://cdn.example/secretneedle/82.ts"), 0);

    let by_input = manager
        .list_queue(
            &QueueFilter {
                regex_pattern: Some("movies".to_string()),
                regex_target: QueueRegexTarget::Input,
                ..QueueFilter::default()
            },
            &QueuePageRequest::default(),
        )
        .await
        .expect("input regex should list");
    assert_eq!(by_input.total, 1);
    assert_eq!(by_input.entries[0].input_name.as_ref(), "movies_portal");

    for target in [QueueRegexTarget::Title, QueueRegexTarget::Group, QueueRegexTarget::Input] {
        let by_url_text = manager
            .list_queue(
                &QueueFilter {
                    regex_pattern: Some("secretneedle".to_string()),
                    regex_target: target,
                    ..QueueFilter::default()
                },
                &QueuePageRequest::default(),
            )
            .await
            .expect("url regex should list");
        assert_eq!(by_url_text.total, 0, "URL text must never match for target {target:?}");
    }

    let invalid = manager
        .list_queue(
            &QueueFilter {
                regex_pattern: Some("(".to_string()),
                regex_target: QueueRegexTarget::Title,
                ..QueueFilter::default()
            },
            &QueuePageRequest::default(),
        )
        .await;
    assert!(matches!(invalid, Err(super::QueueViewError::InvalidRegex(_))));
}

#[test]
fn stats_ring_rolls_over_after_one_hour() {
    let stats = QueueStatsState::new();
    let t0: i64 = 1_700_000_100;
    stats.record_at(t0, 1, 0);
    stats.record_at(t0, 1, 0);
    stats.record_at(t0, 0, 1);

    assert_eq!(stats.rate_per_minute(t0), 2);
    assert_eq!(stats.errors_last_hour(t0), 1);
    assert_eq!(stats.errors_last_hour(t0 + 3540), 1, "minute 59 still counts");
    assert_eq!(stats.errors_last_hour(t0 + 3600), 0, "minute 60 falls out of the window");
    assert_eq!(stats.rate_per_minute(t0 + 3600), 0);

    stats.record_at(t0 + 3600, 1, 0);
    assert_eq!(stats.rate_per_minute(t0 + 3600), 1);
    assert_eq!(stats.errors_last_hour(t0 + 3600), 0);
    assert_eq!(stats.totals(), (3, 1));
}

#[tokio::test]
async fn change_signal_wakes_waiters_on_pause_and_delete() {
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    let seen = manager.queue_change_version();
    let waiter = {
        let manager = Arc::clone(&manager);
        tokio::spawn(async move {
            manager.wait_queue_changed_since(seen).await;
            manager.queue_change_version()
        })
    };
    tokio::task::yield_now().await;
    assert!(!waiter.is_finished());
    manager.pause_queue_type(QueueTaskKind::ProbeLive);
    let woken_version =
        tokio::time::timeout(Duration::from_secs(5), waiter).await.expect("waiter should wake").expect("waiter join");
    assert!(woken_version > seen);
}

async fn bind_test_ctx_with_input(
    manager: &Arc<MetadataUpdateManager>,
    storage_dir: &str,
    input: tuliprox_core::model::ConfigInput,
) -> Arc<tuliprox_session::EventManager> {
    use arc_swap::{ArcSwap, ArcSwapOption};
    use shared::model::ConfigPaths;
    use tuliprox_core::model::{AppConfig, HttpClients, MaintenanceRegistry, SourcesConfig, UpdateGuard};
    use tuliprox_repository::PlaylistStorageState;
    use tuliprox_session::{
        ActiveProviderManager, ActiveUserManager, ConnectionManager, EventManager, SharedStreamManager,
    };

    let input = Arc::new(input);
    let config = tuliprox_core::model::Config {
        storage_dir: storage_dir.to_string(),
        ..tuliprox_core::model::Config::default()
    };
    let app_config = Arc::new(AppConfig {
        config: Arc::new(ArcSwap::from_pointee(config.clone())),
        sources: Arc::new(ArcSwap::from_pointee(SourcesConfig {
            inputs: vec![Arc::clone(&input)],
            ..SourcesConfig::default()
        })),
        hdhomerun: Arc::new(ArcSwapOption::default()),
        plugins: Arc::default(),
        api_proxy: Arc::new(ArcSwapOption::default()),
        file_locks: Arc::new(tuliprox_core::utils::FileLockManager::default()),
        paths: Arc::new(ArcSwap::from_pointee(ConfigPaths {
            home_path: storage_dir.to_string(),
            config_path: storage_dir.to_string(),
            storage_path: storage_dir.to_string(),
            config_file_path: String::new(),
            sources_file_path: String::new(),
            mapping_file_path: None,
            mapping_files_used: None,
            template_file_path: None,
            template_files_used: None,
            failover_file_path: None,
            api_proxy_file_path: String::new(),
            custom_stream_response_path: None,
        })),
        custom_stream_response: Arc::new(ArcSwapOption::default()),
        access_token_secret: [0; 32],
        encrypt_secret: [0; 16],
        media_tools: Arc::new(tuliprox_core::model::MediaToolCapabilities::new()),
        failover: Arc::default(),
    });
    let event_manager = Arc::new(EventManager::new());
    let active_provider = Arc::new(ActiveProviderManager::new(&app_config, &event_manager));
    let shared_stream_manager = Arc::new(SharedStreamManager::new(Arc::clone(&active_provider)));
    let geoip = Arc::new(ArcSwapOption::default());
    let active_users = Arc::new(ActiveUserManager::new(&config, &geoip, &event_manager));
    let connection_manager =
        Arc::new(ConnectionManager::new(&active_users, &active_provider, &shared_stream_manager, &event_manager, None));
    let client = reqwest::Client::new();
    let proxy_manager = tuliprox_core::model::ProxyManager::direct_only(tuliprox_core::model::ProxyClientSet {
        default: client.clone(),
        no_redirect: client.clone(),
        public_no_redirect: client.clone(),
        resource_public_no_redirect: client.clone(),
    });
    let http_clients = Arc::new(HttpClients::new(
        client.clone(),
        client.clone(),
        client.clone(),
        client.clone(),
        client,
        Arc::new(proxy_manager),
    ));

    manager
        .set_ctx(crate::ctx::BoundMetadataUpdateCtx {
            app_config,
            active_provider,
            connection_manager,
            events: event_manager.clone(),
            playlists: Arc::new(PlaylistStorageState::new()),
            update_guard: UpdateGuard::new(),
            http_clients,
            maintenance: Arc::new(MaintenanceRegistry::in_memory()),
            plugins: crate::ctx::WorkerPlugins::default(),
        })
        .await;
    event_manager
}

async fn bind_title_test_ctx(
    manager: &Arc<MetadataUpdateManager>,
    storage_dir: &str,
    input_name: &str,
) -> Arc<tuliprox_session::EventManager> {
    let input = tuliprox_core::model::ConfigInput {
        id: 1,
        name: Arc::from(input_name),
        enabled: true,
        ..tuliprox_core::model::ConfigInput::default()
    };
    bind_test_ctx_with_input(manager, storage_dir, input).await
}

#[tokio::test]
async fn settle_cycle_emits_completed_for_changes_and_stays_silent_without() {
    use shared::model::EventMessage;

    let dir = tempdir().expect("tempdir should be created");
    let storage_dir = dir.path().display().to_string();
    let input = "input_settle";
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    let events = bind_title_test_ctx(&manager, &storage_dir, input).await;
    let mut receiver = events.get_event_channel();

    let (tx, rx) = mpsc::channel::<TaskKey>(8);
    let mut worker = create_test_worker(input, tx, rx, Arc::new(DashMap::new()), Arc::new(AtomicUsize::new(0)));
    worker.bound_ctx = manager.ctx.lock().await.clone();
    let bound_ctx = worker.bound_ctx.clone();

    assert!(worker.flush_and_settle_cycle(input, bound_ctx.as_ref(), true, 0, None).await);
    let completed = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("completion arrives")
        .expect("channel open");
    assert_eq!(completed, EventMessage::InputMetadataUpdatesCompleted(Arc::from(input)));

    assert!(worker.flush_and_settle_cycle(input, bound_ctx.as_ref(), false, 0, None).await);
    let silent = tokio::time::timeout(Duration::from_millis(50), receiver.recv()).await;
    assert!(silent.is_err(), "a cycle without changes emits no completion: {silent:?}");
}

#[tokio::test]
async fn regex_on_title_and_group_reads_the_btree_item() {
    use tuliprox_repository::{get_input_storage_path, xtream_get_file_path, BPlusTree, BPlusTreeUpdate};

    let dir = tempdir().expect("tempdir should be created");
    let input_name = "input_titles";
    let storage_dir = dir.path().display().to_string();

    let storage_path = get_input_storage_path(input_name, &storage_dir).await.expect("storage path");
    let video_path = xtream_get_file_path(&storage_path, XtreamCluster::Video);
    let item = XtreamPlaylistItem {
        virtual_id: VirtualId::new(42),
        provider_id: 42,
        name: Arc::from("Plain Name"),
        logo: Arc::from(""),
        logo_small: Arc::from(""),
        group: Arc::from("Premiere Group"),
        title: Arc::from("Secretneedle Movie"),
        parent_code: Arc::from(""),
        rec: Arc::from(""),
        url: Arc::from("http://cdn.example/zeta-only/42.ts"),
        epg_channel_id: None,
        xtream_cluster: XtreamCluster::Video,
        additional_properties: None,
        item_type: PlaylistItemType::Video,
        category_id: 0,
        input_name: Arc::from(input_name),
        channel_no: 0,
        source_ordinal: 0,
        input_stream_id: Arc::from("42"),
        upstream_user_agent: None,
        input_url: Arc::from(""),
    };
    BPlusTree::<u32, XtreamPlaylistItem>::new().store(&video_path).expect("tree creation should succeed");
    let mut tree = BPlusTreeUpdate::<u32, XtreamPlaylistItem>::try_new_with_backoff(&video_path)
        .expect("tree open should succeed");
    let batch: Vec<(&u32, &XtreamPlaylistItem)> = vec![(&item.provider_id, &item)];
    let prepared = BPlusTreeUpdate::<u32, XtreamPlaylistItem>::prepare_upsert_batch(&batch)
        .expect("batch preparation should succeed");
    tree.upsert_batch_encoded(prepared).expect("batch upsert should succeed");
    tree.commit().expect("tree commit should succeed");

    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    bind_title_test_ctx(&manager, &storage_dir, input_name).await;
    insert_pending(&manager, input_name, vod_task(42, ResolveReason::Info.into()), 0);

    let by_title = manager
        .list_queue(
            &QueueFilter {
                regex_pattern: Some("Secretneedle".to_string()),
                regex_target: QueueRegexTarget::Title,
                ..QueueFilter::default()
            },
            &QueuePageRequest::default(),
        )
        .await
        .expect("title regex should list");
    assert_eq!(by_title.total, 1);
    assert_eq!(by_title.entries[0].title.as_deref(), Some("Secretneedle Movie"));
    assert_eq!(by_title.entries[0].group.as_deref(), Some("Premiere Group"));

    let by_group = manager
        .list_queue(
            &QueueFilter {
                regex_pattern: Some("Premiere".to_string()),
                regex_target: QueueRegexTarget::Group,
                ..QueueFilter::default()
            },
            &QueuePageRequest::default(),
        )
        .await
        .expect("group regex should list");
    assert_eq!(by_group.total, 1);

    let by_url_text = manager
        .list_queue(
            &QueueFilter {
                regex_pattern: Some("zeta-only".to_string()),
                regex_target: QueueRegexTarget::Title,
                ..QueueFilter::default()
            },
            &QueuePageRequest::default(),
        )
        .await
        .expect("url regex should list");
    assert_eq!(by_url_text.total, 0, "the stored item URL must never match a title regex");
}

#[tokio::test]
async fn listing_order_is_stable_across_pages_and_new_entry_lands_last() {
    let manager = MetadataUpdateManager::new(CancellationToken::new());
    let stream_key = TaskKey::Stream { scope: Arc::from("portal"), id: Arc::from("s_old") };
    let oldest_b = insert_pending(&manager, "input_b", stream_task("s_old", "http://cdn.example/old.ts"), 0);
    let oldest_a = insert_pending(&manager, "input_a", vod_task(9, ResolveReason::Info.into()), 0);
    let mid_a_low = insert_pending(&manager, "input_a", vod_task(1, ResolveReason::Info.into()), 0);
    let mid_a_high = insert_pending(&manager, "input_a", vod_task(3, ResolveReason::Info.into()), 0);
    let mid_b = insert_pending(&manager, "input_b", vod_task(2, ResolveReason::Info.into()), 0);
    set_enqueued_at(&manager, &oldest_b, 50);
    set_enqueued_at(&manager, &oldest_a, 50);
    set_enqueued_at(&manager, &mid_a_low, 100);
    set_enqueued_at(&manager, &mid_a_high, 100);
    set_enqueued_at(&manager, &mid_b, 100);

    let expected: Vec<(Arc<str>, TaskKey)> = vec![
        (Arc::from("input_a"), TaskKey::Vod(9)),
        (Arc::from("input_b"), stream_key),
        (Arc::from("input_a"), TaskKey::Vod(1)),
        (Arc::from("input_a"), TaskKey::Vod(3)),
        (Arc::from("input_b"), TaskKey::Vod(2)),
    ];
    let page_keys = |entries: &[super::QueueEntryView]| -> Vec<(Arc<str>, TaskKey)> {
        entries
            .iter()
            .map(|entry| (Arc::clone(&entry.input_name), entry.task_key.clone().expect("task row has a key")))
            .collect()
    };

    let page1 = manager
        .list_queue(&QueueFilter::default(), &QueuePageRequest { page: 1, page_size: 2 })
        .await
        .expect("page 1 should list");
    assert_eq!(page1.total, 5);
    assert_eq!(page_keys(&page1.entries), expected[0..2]);

    let late = insert_pending(&manager, "input_a", vod_task(10, ResolveReason::Info.into()), 0);
    set_enqueued_at(&manager, &late, 200);

    let page2 = manager
        .list_queue(&QueueFilter::default(), &QueuePageRequest { page: 2, page_size: 2 })
        .await
        .expect("page 2 should list");
    assert_eq!(page2.total, 6);
    assert_eq!(page_keys(&page2.entries), expected[2..4]);

    let page3 = manager
        .list_queue(&QueueFilter::default(), &QueuePageRequest { page: 3, page_size: 2 })
        .await
        .expect("page 3 should list");
    assert_eq!(page3.total, 6);
    assert_eq!(
        page_keys(&page3.entries),
        vec![(Arc::from("input_b"), TaskKey::Vod(2)), (Arc::from("input_a"), TaskKey::Vod(10))]
    );

    let page4 = manager
        .list_queue(&QueueFilter::default(), &QueuePageRequest { page: 4, page_size: 2 })
        .await
        .expect("page 4 should list");
    assert_eq!(page4.total, 6);
    assert_eq!(page_keys(&page4.entries), Vec::<(Arc<str>, TaskKey)>::new());

    let mut seen = page_keys(&page1.entries);
    seen.extend(page_keys(&page2.entries));
    seen.extend(page_keys(&page3.entries));
    seen.extend(page_keys(&page4.entries));
    let mut full_expected = expected;
    full_expected.push((Arc::from("input_a"), TaskKey::Vod(10)));
    assert_eq!(seen, full_expected);
}

#[tokio::test]
async fn ignore_survives_worker_persist_of_same_key_after_reload() {
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    let input = "input_w";
    let resolve_task = vod_task(41, ResolveReason::Info.into());
    let probe_task = stream_task("stream_41", "http://cdn.example/41.ts");
    let resolve_key = TaskKey::Vod(41);
    let probe_key = TaskKey::Stream { scope: Arc::from("portal"), id: Arc::from("stream_41") };

    let now_ts = chrono::Utc::now().timestamp();
    let resolve_until_ts = now_ts + 3600;
    let probe_until_ts = now_ts + 7200;
    manager
        .enqueue_suppressions
        .insert((ScopedTaskKey::new(Arc::from(input), resolve_key.clone()), RetryDomain::Resolve), resolve_until_ts);
    manager
        .enqueue_suppressions
        .insert((ScopedTaskKey::new(Arc::from(input), probe_key.clone()), RetryDomain::Probe), probe_until_ts);

    let dir = tempdir().expect("tempdir should be created");
    let path = dir.path().join("metadata_retry_state.db");
    persist_queue_ignore_to_disk(&path, &resolve_key, RetryDomain::Resolve, resolve_until_ts)
        .expect("resolve ignore should persist");
    persist_queue_ignore_to_disk(&path, &probe_key, RetryDomain::Probe, probe_until_ts)
        .expect("probe ignore should persist");

    // The worker snapshot predates the ignores: an earlier resolve deadline
    // and no probe state. A delete-style persist covers the probe key.
    let (tx, rx) = mpsc::channel::<TaskKey>(8);
    let mut worker = create_test_worker(input, tx, rx, Arc::new(DashMap::new()), Arc::new(AtomicUsize::new(0)));
    worker.enqueue_suppressions = Arc::clone(&manager.enqueue_suppressions);
    worker.resolve_enqueue_suppressions = Arc::clone(&manager.resolve_enqueue_suppressions);
    worker.metadata_retry_state_path = Some(path.clone());
    let stale_resolve = TaskRetryState {
        resolve: Some(RetryState {
            attempts: 3,
            next_allowed_at_ts: now_ts + 10,
            cooldown_until_ts: Some(now_ts + 10),
            last_error: Some("boom".to_string()),
            source_last_modified: None,
            ignored_until_ts: None,
        }),
        probe: None,
        tmdb: None,
        updated_at_ts: now_ts,
    };
    worker.dirty_retry_state_keys.insert(resolve_key.clone());
    worker.persist_metadata_retry_state(&resolve_key, Some(&stale_resolve)).await;
    worker.dirty_retry_state_keys.insert(probe_key.clone());
    worker.persist_metadata_retry_state(&probe_key, None).await;

    let loaded = load_metadata_retry_states_from_disk(&path).expect("ignore state should load");
    let loaded_resolve = loaded.get(&resolve_key).expect("resolve key still stored");
    // The resolve-domain ignore wins over the stale worker snapshot; the
    // snapshot cooldown stays untouched and the probe slot stays empty.
    let loaded_resolve_state = loaded_resolve.resolve.as_ref().expect("resolve state stored");
    assert_eq!(loaded_resolve_state.ignored_until_ts, Some(resolve_until_ts));
    assert_eq!(loaded_resolve_state.cooldown_until_ts, Some(now_ts + 10));
    assert!(loaded_resolve.probe.is_none());
    let loaded_probe = loaded.get(&probe_key).expect("probe key still stored");
    assert!(loaded_probe.resolve.is_none());
    let loaded_probe_state = loaded_probe.probe.as_ref().expect("probe state stored");
    assert_eq!(loaded_probe_state.ignored_until_ts, Some(probe_until_ts));
    assert_eq!(loaded_probe_state.cooldown_until_ts, None);

    let reloaded = MetadataUpdateManager::new(CancellationToken::new());
    reloaded.rebuild_queue_suppressions_for_input(&Arc::from(input), &loaded, now_ts);
    assert!(reloaded.should_skip_enqueue_cached(input, &resolve_task), "resolve ignore survives worker persist");
    assert!(reloaded.should_skip_enqueue_cached(input, &probe_task), "probe ignore survives worker delete persist");
    assert!(!reloaded.should_skip_enqueue_cached(input, &vod_task(42, ResolveReason::Info.into())));
}

#[tokio::test(start_paused = true)]
async fn paused_head_task_does_not_block_unpaused_work() {
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    let (tx, rx) = mpsc::channel::<TaskKey>(8);
    let resolve_task = vod_task(7, ResolveReason::Info.into());
    let probe_task = stream_task("s1", "http://x/1.ts");
    let probe_key = TaskKey::from_task(&probe_task);
    let pending = pending_with(&[(resolve_task.clone(), 3), (probe_task, 4)]);
    let mut worker = create_test_worker("input_a", tx.clone(), rx, Arc::clone(&pending), Arc::new(AtomicUsize::new(2)));
    worker.queue_pause = Arc::clone(&manager.queue_pause);
    worker.failed_clusters.insert(XtreamCluster::Video);
    manager.pause_queue_type(QueueTaskKind::ResolveVod);
    let outcome = worker.gate_parked_task(&TaskKey::Vod(7), 3, &resolve_task);
    assert_eq!(outcome, QueuePauseGate::Parked);
    assert!(worker.failed_clusters.is_empty(), "parked worker releases its cached db handles");
    assert_eq!(worker.parked.iter().collect::<Vec<_>>(), vec![&TaskKey::Vod(7)]);
    assert!(worker.receiver.is_empty(), "paused key never goes back into the channel");
    assert_eq!(pending.len(), 2, "both entries stay queued");
    assert!(worker.take_runnable_parked_task().is_none(), "paused head stays parked");

    // Unpaused channel work still runs behind the parked head.
    tx.send(probe_key.clone()).await.expect("probe key sends");
    let settings = long_idle_settings();
    let waited = worker.wait_for_runnable_task(&settings).await;
    assert_eq!(waited.map(|(key, _task, generation)| (key, generation)), Some((probe_key, 4)));
    assert_eq!(worker.parked.len(), 1, "paused head remains parked");
}

#[tokio::test(start_paused = true)]
async fn unpaused_scheduled_task_runs_behind_parked_paused_head() {
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    let (tx, rx) = mpsc::channel::<TaskKey>(8);
    let resolve_task = vod_task(7, ResolveReason::Info.into());
    let probe_task = stream_task("s1", "http://x/1.ts");
    let probe_key = TaskKey::from_task(&probe_task);
    let pending = pending_with(&[(resolve_task.clone(), 3), (probe_task, 4)]);
    let pending_count = Arc::new(AtomicUsize::new(2));
    let mut worker = create_test_worker("input_a", tx, rx, Arc::clone(&pending), Arc::clone(&pending_count));
    worker.queue_pause = Arc::clone(&manager.queue_pause);
    manager.pause_queue_type(QueueTaskKind::ResolveVod);
    assert_eq!(worker.gate_parked_task(&TaskKey::Vod(7), 3, &resolve_task), QueuePauseGate::Parked);
    let requeue_at_ts = chrono::Utc::now().timestamp() + 5;
    worker.schedule_requeue_at(probe_key.clone(), requeue_at_ts);

    let settings = long_idle_settings();
    let handle = tokio::spawn(async move { worker.wait_for_runnable_task(&settings).await });
    for _ in 0..10 {
        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        if handle.is_finished() {
            break;
        }
    }
    assert!(handle.is_finished(), "worker parks on select until the scheduled requeue lands, without spinning");
    let waited = handle.await.expect("worker wait should complete");
    assert_eq!(waited.map(|(key, _task, generation)| (key, generation)), Some((probe_key, 4)));
    assert_eq!(pending_count.load(Ordering::Relaxed), 2, "pending count stays exact");
    assert_eq!(pending.len(), 2, "both entries stay queued");
}

#[tokio::test(start_paused = true)]
async fn wait_parks_paused_channel_keys_directly_in_order() {
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    let (tx, rx) = mpsc::channel::<TaskKey>(16);
    let task7 = vod_task(7, ResolveReason::Info.into());
    let task8 = vod_task(8, ResolveReason::Info.into());
    let task9 = vod_task(9, ResolveReason::Info.into());
    let pending = pending_with(&[(task7.clone(), 3), (task8.clone(), 4), (task9.clone(), 5)]);
    let mut worker = create_test_worker("input_a", tx.clone(), rx, pending, Arc::new(AtomicUsize::new(3)));
    worker.queue_pause = Arc::clone(&manager.queue_pause);
    manager.pause_queue_global();
    for key in [TaskKey::Vod(7), TaskKey::Vod(8), TaskKey::Vod(9)] {
        tx.try_send(key).expect("channel key sends");
    }

    let settings = long_idle_settings();
    let waited = tokio::time::timeout(Duration::ZERO, worker.wait_for_runnable_task(&settings)).await;
    assert!(waited.is_err(), "paused channel keys park inside the wait instead of returning");
    assert_eq!(
        worker.parked.iter().cloned().collect::<Vec<_>>(),
        vec![TaskKey::Vod(7), TaskKey::Vod(8), TaskKey::Vod(9)],
        "drained paused keys wait parked in channel order"
    );

    manager.resume_queue_global();
    let promoted: Vec<TaskKey> =
        std::iter::from_fn(|| worker.take_runnable_parked_task().map(|(key, _, _)| key)).collect();
    assert_eq!(promoted, vec![TaskKey::Vod(7), TaskKey::Vod(8), TaskKey::Vod(9)]);
}

#[tokio::test(start_paused = true)]
async fn wait_returns_drain_parked_task_after_generation_bump_without_idle_wait() {
    let (tx, rx) = mpsc::channel::<TaskKey>(8);
    let key = TaskKey::Vod(7);
    let pending = pending_with(&[(vod_task(7, ResolveReason::Info.into()), 3)]);
    let pending_count = Arc::new(AtomicUsize::new(1));
    let mut worker = create_test_worker("input_a", tx.clone(), rx, Arc::clone(&pending), Arc::clone(&pending_count));
    let cancel_token = worker.cancel_token.clone();
    tx.try_send(key.clone()).expect("channel key sends");

    // Simulate a merge racing the drain: it holds the task lock while the
    // snapshot reads generation 3, then stores the merged task with
    // generation 4 before releasing the lock. The drain parks the key on
    // the generation mismatch; nothing paused and no new signal follows.
    let merged_task = vod_task(7, ResolveReason::MissingDetails.into());
    let merger_ready = Arc::new(AtomicBool::new(false));
    let merger_pending = Arc::clone(&pending);
    let merger_key = key.clone();
    let merger_ready_flag = Arc::clone(&merger_ready);
    let bumped_task = merged_task.clone();
    std::thread::spawn(move || {
        let entry = merger_pending.get(&merger_key).expect("pending entry exists");
        let mut task = entry.task.lock();
        merger_ready_flag.store(true, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(300));
        *task = bumped_task;
        entry.generation.store(4, Ordering::Relaxed);
    });
    while !merger_ready.load(Ordering::Relaxed) {
        tokio::task::yield_now().await;
    }

    let settings = long_idle_settings();
    let clock_start = tokio::time::Instant::now();
    let handle = tokio::spawn(async move { worker.wait_for_runnable_task(&settings).await });
    let real_deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !handle.is_finished() && std::time::Instant::now() < real_deadline {
        tokio::task::yield_now().await;
    }
    let finished_without_idle_wait = handle.is_finished();
    if !finished_without_idle_wait {
        cancel_token.cancel();
    }
    let waited = handle.await.expect("worker wait should complete");

    assert!(finished_without_idle_wait, "drain-parked runnable task returns without the idle timeout");
    assert_eq!(waited, Some((key, merged_task, 4)), "the merged snapshot runs");
    assert!(
        tokio::time::Instant::now() - clock_start < Duration::from_secs(10),
        "clock stays far below the idle timeout"
    );
    assert_eq!(pending_count.load(Ordering::Relaxed), 1, "pending count stays exact");
    assert_eq!(pending.len(), 1, "the entry stays queued");
}

#[tokio::test(start_paused = true)]
async fn prefetch_takes_runnable_parked_tasks_before_the_channel() {
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    let (tx, rx) = mpsc::channel::<TaskKey>(16);
    let task7 = vod_task(7, ResolveReason::Info.into());
    let task8 = vod_task(8, ResolveReason::Info.into());
    let pending = pending_with(&[
        (task7.clone(), 3),
        (task8.clone(), 4),
        (vod_task(9, ResolveReason::Info.into()), 5),
        (vod_task(10, ResolveReason::Info.into()), 6),
    ]);
    let mut worker = create_test_worker("input_a", tx.clone(), rx, pending, Arc::new(AtomicUsize::new(4)));
    worker.queue_pause = Arc::clone(&manager.queue_pause);
    manager.pause_queue_global();
    assert_eq!(worker.gate_parked_task(&TaskKey::Vod(7), 3, &task7), QueuePauseGate::Parked);
    assert_eq!(worker.gate_parked_task(&TaskKey::Vod(8), 4, &task8), QueuePauseGate::Parked);

    // The channel stays fed while the parked tasks resume.
    manager.resume_queue_global();
    tx.try_send(TaskKey::Vod(9)).expect("channel key sends");
    tx.try_send(TaskKey::Vod(10)).expect("channel key sends");

    assert_eq!(
        worker.prefetch_next_task().map(|(key, _task, generation)| (key, generation)),
        Some((TaskKey::Vod(7), 3)),
        "resumed parked tasks prefetch before channel keys"
    );
    assert_eq!(
        worker.prefetch_next_task().map(|(key, _task, generation)| (key, generation)),
        Some((TaskKey::Vod(8), 4))
    );
    assert_eq!(
        worker.prefetch_next_task().map(|(key, _task, generation)| (key, generation)),
        Some((TaskKey::Vod(9), 5)),
        "channel keys follow in order"
    );
    assert_eq!(
        worker.prefetch_next_task().map(|(key, _task, generation)| (key, generation)),
        Some((TaskKey::Vod(10), 6))
    );
    assert!(worker.prefetch_next_task().is_none());
}

#[test]
fn full_channel_with_paused_keys_loses_no_key() {
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    let (tx, rx) = mpsc::channel::<TaskKey>(1);
    let task7 = vod_task(7, ResolveReason::Info.into());
    let task8 = vod_task(8, ResolveReason::Info.into());
    let task9 = vod_task(9, ResolveReason::Info.into());
    let pending = pending_with(&[(task7.clone(), 3), (task8.clone(), 4), (task9.clone(), 5)]);
    let pending_count = Arc::new(AtomicUsize::new(3));
    let mut worker = create_test_worker("input_a", tx.clone(), rx, Arc::clone(&pending), Arc::clone(&pending_count));
    worker.queue_pause = Arc::clone(&manager.queue_pause);
    tx.try_send(TaskKey::Vod(9)).expect("channel key fills the channel");
    manager.pause_queue_global();

    assert_eq!(worker.gate_parked_task(&TaskKey::Vod(7), 3, &task7), QueuePauseGate::Parked);
    assert_eq!(worker.gate_parked_task(&TaskKey::Vod(8), 4, &task8), QueuePauseGate::Parked);
    // A repeated park of the same key stays a single parked entry.
    assert_eq!(worker.gate_parked_task(&TaskKey::Vod(7), 3, &task7), QueuePauseGate::Parked);

    assert_eq!(worker.parked.iter().cloned().collect::<Vec<_>>(), vec![TaskKey::Vod(7), TaskKey::Vod(8)]);
    assert_eq!(worker.receiver.try_recv(), Ok(TaskKey::Vod(9)), "the channel key survives full-channel parking");
    assert_eq!(pending.len(), 3);
    assert_eq!(pending_count.load(Ordering::Relaxed), 3, "pending count stays exact");
}

#[test]
fn resume_runs_parked_tasks_in_order() {
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    let (tx, rx) = mpsc::channel::<TaskKey>(8);
    let task7 = vod_task(7, ResolveReason::Info.into());
    let task8 = vod_task(8, ResolveReason::Info.into());
    let task9 = vod_task(9, ResolveReason::Info.into());
    let pending = pending_with(&[(task7.clone(), 3), (task8.clone(), 4), (task9.clone(), 5)]);
    let mut worker = create_test_worker("input_a", tx, rx, pending, Arc::new(AtomicUsize::new(3)));
    worker.queue_pause = Arc::clone(&manager.queue_pause);
    manager.pause_queue_type(QueueTaskKind::ResolveVod);
    for (task, generation) in [(&task7, 3), (&task8, 4), (&task9, 5)] {
        assert_eq!(worker.gate_parked_task(&TaskKey::from_task(task), generation, task), QueuePauseGate::Parked);
    }
    assert!(worker.take_runnable_parked_task().is_none(), "nothing promotes while paused");

    manager.resume_queue_type(QueueTaskKind::ResolveVod);
    let promoted: Vec<TaskKey> =
        std::iter::from_fn(|| worker.take_runnable_parked_task().map(|(key, _, _)| key)).collect();
    assert_eq!(promoted, vec![TaskKey::Vod(7), TaskKey::Vod(8), TaskKey::Vod(9)], "parked tasks run in order");
    assert_eq!(worker.parked, std::collections::VecDeque::new());
}

#[test]
fn task_deleted_while_parked_never_runs() {
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    let (tx, rx) = mpsc::channel::<TaskKey>(8);
    let task = vod_task(7, ResolveReason::Info.into());
    let pending = pending_with(&[(task.clone(), 3)]);
    let mut worker = create_test_worker("input_a", tx, rx, Arc::clone(&pending), Arc::new(AtomicUsize::new(1)));
    worker.queue_pause = Arc::clone(&manager.queue_pause);
    manager.pause_queue_global();
    let key = TaskKey::Vod(7);
    assert_eq!(worker.gate_parked_task(&key, 3, &task), QueuePauseGate::Parked);

    pending.remove(&key);
    assert!(worker.take_runnable_parked_task().is_none(), "a task deleted while parked never runs");
    assert!(worker.parked.is_empty(), "the deleted parked key is dropped");
    assert_eq!(worker.gate_parked_task(&key, 3, &task), QueuePauseGate::Gone);
}

#[tokio::test(start_paused = true)]
async fn shutdown_while_all_tasks_parked_ends_the_worker_wait() {
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    let (tx, rx) = mpsc::channel::<TaskKey>(8);
    let task = vod_task(7, ResolveReason::Info.into());
    let mut worker =
        create_test_worker("input_a", tx, rx, pending_with(&[(task.clone(), 3)]), Arc::new(AtomicUsize::new(1)));
    worker.queue_pause = Arc::clone(&manager.queue_pause);
    worker.cancel_token = (*manager.cancel_token.load_full()).clone();
    manager.pause_queue_global();
    assert_eq!(worker.gate_parked_task(&TaskKey::Vod(7), 3, &task), QueuePauseGate::Parked);

    let settings = long_idle_settings();
    let handle = tokio::spawn(async move { worker.wait_for_runnable_task(&settings).await });
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert!(!handle.is_finished(), "all-paused worker waits on select");

    manager.shutdown();
    assert_eq!(handle.await.expect("worker wait should complete"), None, "shutdown ends the parked wait");
}

#[tokio::test]
async fn ignored_key_that_reaches_the_queue_never_runs_and_keeps_its_ignore() {
    let dir = tempdir().expect("tempdir should be created");
    let path = dir.path().join("metadata_retry_state.db");
    let now_ts = chrono::Utc::now().timestamp();
    let ignore_until_ts = now_ts + 3600;
    let key = TaskKey::Vod(41);
    persist_queue_ignore_to_disk(&path, &key, RetryDomain::Resolve, ignore_until_ts).expect("ignore persists");

    let (tx, rx) = mpsc::channel::<TaskKey>(8);
    let pending = pending_with(&[(vod_task(41, ResolveReason::Info.into()), 3)]);
    let mut worker =
        create_test_worker("input_ignored", tx.clone(), rx, Arc::clone(&pending), Arc::new(AtomicUsize::new(1)));
    let scheduled_requeues = Arc::clone(&worker.scheduled_requeues);
    let cancel_token = worker.cancel_token.clone();
    // The key reached the queue before enqueue-time state loaded; the
    // worker-side retry state carries the ignore from disk.
    worker.retry_states.insert(
        key.clone(),
        TaskRetryState {
            resolve: Some(RetryState {
                attempts: 0,
                next_allowed_at_ts: 0,
                cooldown_until_ts: None,
                last_error: None,
                source_last_modified: None,
                ignored_until_ts: Some(ignore_until_ts),
            }),
            probe: None,
            tmdb: None,
            updated_at_ts: now_ts,
        },
    );
    worker.metadata_retry_loaded = true;
    worker.metadata_retry_state_path = Some(path.clone());
    tx.try_send(key.clone()).expect("ignored key reaches the queue channel");

    let handle = tokio::spawn(worker.run());
    for _ in 0..1000 {
        if pending.is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    cancel_token.cancel();
    handle.await.expect("worker run completes");

    assert!(pending.is_empty(), "ignored task is removed from the queue without running");
    assert!(scheduled_requeues.is_empty(), "ignored task is not scheduled for a retry run");
    let loaded = load_metadata_retry_states_from_disk(&path).expect("ignore state should load");
    let state =
        loaded.get(&key).expect("ignored key still stored").resolve.as_ref().expect("resolve ignore still stored");
    assert_eq!(state.ignored_until_ts, Some(ignore_until_ts), "the ignore survives on disk");
    assert_eq!(state.attempts, 0, "the ignored task never executed");
}

#[tokio::test]
async fn run_skips_live_enqueue_suppression_without_retry_state_ignore() {
    let dir = tempdir().expect("tempdir should be created");
    let path = dir.path().join("metadata_retry_state.db");
    let now_ts = chrono::Utc::now().timestamp();
    let ignore_until_ts = now_ts + 3600;
    let input = "input_live_ignore";
    let key = TaskKey::Vod(41);

    let (tx, rx) = mpsc::channel::<TaskKey>(8);
    let pending = pending_with(&[(vod_task(41, ResolveReason::Info.into()), 3)]);
    let pending_count = Arc::new(AtomicUsize::new(1));
    let mut worker = create_test_worker(input, tx.clone(), rx, Arc::clone(&pending), Arc::clone(&pending_count));
    let scheduled_requeues = Arc::clone(&worker.scheduled_requeues);
    let cancel_token = worker.cancel_token.clone();
    // The ignore landed after enqueue and lives only in the shared map;
    // the worker retry state holds no ignore for this key.
    worker
        .enqueue_suppressions
        .insert((ScopedTaskKey::new(Arc::from(input), key.clone()), RetryDomain::Resolve), ignore_until_ts);
    worker.retry_states.insert(
        key.clone(),
        TaskRetryState {
            resolve: Some(RetryState {
                attempts: 0,
                next_allowed_at_ts: 0,
                cooldown_until_ts: None,
                last_error: None,
                source_last_modified: None,
                ignored_until_ts: None,
            }),
            probe: None,
            tmdb: None,
            updated_at_ts: now_ts,
        },
    );
    assert_eq!(
        worker
            .retry_states
            .get(&key)
            .and_then(|state| state.get(RetryDomain::Resolve))
            .and_then(|state| state.ignored_until_ts),
        None,
        "retry state holds no ignore for the key"
    );
    worker.metadata_retry_loaded = true;
    worker.metadata_retry_state_path = Some(path.clone());
    worker.last_retry_state_prune_at_ts = Some(now_ts);
    tx.try_send(key.clone()).expect("key reaches the queue channel");

    let handle = tokio::spawn(worker.run());
    for _ in 0..1000 {
        if pending.is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    cancel_token.cancel();
    handle.await.expect("worker run completes");

    assert_eq!(pending_count.load(Ordering::Relaxed), 0, "skipped task leaves the pending count at zero");
    assert!(pending.is_empty(), "skipped task left the queue");
    assert!(scheduled_requeues.is_empty(), "skipped task is not scheduled for a retry run");
    let loaded = load_metadata_retry_states_from_disk(&path).expect("retry state should load");
    assert!(!loaded.contains_key(&key), "skipped task never executed, so no retry attempt was persisted");
}

#[tokio::test]
async fn probe_ignore_on_vod_does_not_block_resolve_and_vice_versa() {
    let manager = MetadataUpdateManager::new(CancellationToken::new());
    let input = "input_domains";
    let probe_only = vod_task(41, ResolveReason::Probe.into());
    let resolve_task = vod_task(41, ResolveReason::Info.into());
    let probe_id = insert_pending(&manager, input, probe_only.clone(), 0);
    assert_eq!(
        manager.ignore_queue_entries(std::slice::from_ref(&probe_id)).await,
        QueueActionResult { matched: 1, skipped: 0 }
    );
    assert!(manager.should_skip_enqueue_cached(input, &probe_only), "probe ignore blocks the probe-only task");
    assert!(!manager.should_skip_enqueue_cached(input, &resolve_task), "probe ignore must not block resolve");

    let resolve_id = insert_pending(&manager, input, resolve_task.clone(), 0);
    let other = MetadataUpdateManager::new(CancellationToken::new());
    // A resolve ignore on a fresh manager must not block the probe-only task.
    let resolve_id2 = insert_pending(&other, input, resolve_task.clone(), 0);
    assert_eq!(
        other.ignore_queue_entries(std::slice::from_ref(&resolve_id2)).await,
        QueueActionResult { matched: 1, skipped: 0 }
    );
    assert!(other.should_skip_enqueue_cached(input, &resolve_task), "resolve ignore blocks resolve");
    assert!(!other.should_skip_enqueue_cached(input, &probe_only), "resolve ignore must not block probe");
    let _ = resolve_id;
}

#[tokio::test]
async fn reenqueue_after_delete_gets_a_fresh_generation() {
    let generation_counter = AtomicU64::new(1);
    let (tx, _rx) = mpsc::channel::<TaskKey>(8);
    let pending_tasks: Arc<DashMap<TaskKey, PendingTask>> = Arc::new(DashMap::new());
    let pending_task_count = Arc::new(AtomicUsize::new(0));
    MetadataUpdateManager::submit_task(
        tx.clone(),
        Arc::clone(&pending_tasks),
        Arc::clone(&pending_task_count),
        "input_gen",
        16,
        &generation_counter,
        vod_task(91, ResolveReason::Info.into()),
    )
    .await;
    let first_generation =
        pending_tasks.get(&TaskKey::Vod(91)).expect("first entry").generation.load(Ordering::Relaxed);
    pending_tasks.remove(&TaskKey::Vod(91));
    MetadataUpdateManager::submit_task(
        tx,
        pending_tasks.clone(),
        pending_task_count,
        "input_gen",
        16,
        &generation_counter,
        vod_task(91, ResolveReason::Info.into()),
    )
    .await;
    let second_generation =
        pending_tasks.get(&TaskKey::Vod(91)).expect("second entry").generation.load(Ordering::Relaxed);
    assert_ne!(first_generation, second_generation, "re-enqueued entry must not reuse the deleted generation");
}

#[test]
fn ignore_persist_aborts_on_unreadable_retry_db() {
    let dir = tempdir().expect("tempdir should be created");
    let path = dir.path().join("metadata_retry_state.db");
    std::fs::write(&path, b"not a btree database at all........").expect("corrupt fixture");
    let until_ts = chrono::Utc::now().timestamp() + 3600;
    let result = persist_queue_ignore_to_disk(&path, &TaskKey::Vod(41), RetryDomain::Probe, until_ts);
    assert!(result.is_err(), "a read error must abort the ignore write instead of overwriting sibling domains");
}

#[test]
fn stats_records_into_the_current_minute() {
    let stats = QueueStatsState::new();
    let now_ts = 1_700_000_100;
    stats.record_at(now_ts, 1, 0);
    assert_eq!(stats.rate_per_minute(now_ts), 1);
    assert_eq!(stats.rate_per_minute(now_ts + 60), 0);
}

#[test]
fn ignore_batch_persists_domains_per_key_without_touching_siblings() {
    let dir = tempdir().expect("tempdir should be created");
    let path = dir.path().join("metadata_retry_state.db");
    let now_ts = chrono::Utc::now().timestamp();
    persist_queue_ignore_to_disk(&path, &TaskKey::Vod(41), RetryDomain::Resolve, now_ts + 3600)
        .expect("resolve ignore should persist");
    persist_queue_ignore_to_disk(&path, &TaskKey::Vod(41), RetryDomain::Probe, now_ts + 7200)
        .expect("probe ignore should persist");
    persist_queue_ignore_to_disk(&path, &TaskKey::Vod(42), RetryDomain::Resolve, now_ts + 1800)
        .expect("sibling key should persist");

    persist_queue_ignore_to_disk(&path, &TaskKey::Vod(41), RetryDomain::Probe, now_ts + 9000)
        .expect("probe rewrite should persist");

    let loaded = load_metadata_retry_states_from_disk(&path).expect("ignore state should load");
    let bundle = loaded.get(&TaskKey::Vod(41)).expect("vod 41 stored");
    assert_eq!(bundle.resolve.as_ref().map(|state| state.ignored_until_ts), Some(Some(now_ts + 3600)));
    assert_eq!(bundle.probe.as_ref().map(|state| state.ignored_until_ts), Some(Some(now_ts + 9000)));
    let sibling = loaded.get(&TaskKey::Vod(42)).expect("vod 42 stored");
    assert_eq!(sibling.resolve.as_ref().map(|state| state.ignored_until_ts), Some(Some(now_ts + 1800)));
}

#[test]
fn ignore_batch_persists_multi_key_slice_in_one_write() {
    let dir = tempdir().expect("tempdir should be created");
    let path = dir.path().join("metadata_retry_state.db");
    let now_ts = 1_700_000_000;
    // A normal probe backoff on an untouched key must survive the batch.
    let untouched = TaskRetryState {
        resolve: None,
        probe: Some(RetryState {
            attempts: 2,
            next_allowed_at_ts: now_ts + 600,
            cooldown_until_ts: Some(now_ts + 600),
            last_error: Some("probe timeout".to_string()),
            source_last_modified: None,
            ignored_until_ts: None,
        }),
        tmdb: None,
        updated_at_ts: now_ts,
    };
    persist_metadata_retry_state_to_disk(&path, &TaskKey::Vod(43), Some(&untouched))
        .expect("untouched backoff should persist");

    let stream_key = TaskKey::Stream { scope: Arc::from("portal"), id: Arc::from("http://cdn.example/9.ts") };
    persist_queue_ignores_to_disk(
        &path,
        &[
            (TaskKey::Vod(41), RetryDomain::Resolve, now_ts + 3600),
            (TaskKey::Vod(41), RetryDomain::Probe, now_ts + 7200),
            (TaskKey::Vod(42), RetryDomain::Resolve, now_ts + 1800),
            (stream_key.clone(), RetryDomain::Probe, now_ts + 5400),
        ],
    )
    .expect("batch ignores should persist");

    let loaded = load_metadata_retry_states_from_disk(&path).expect("batch state should load");
    let bundle = loaded.get(&TaskKey::Vod(41)).expect("vod 41 stored");
    assert_eq!(bundle.resolve.as_ref().and_then(|state| state.ignored_until_ts), Some(now_ts + 3600));
    assert_eq!(bundle.probe.as_ref().and_then(|state| state.ignored_until_ts), Some(now_ts + 7200));
    assert_eq!(bundle.resolve.as_ref().and_then(|state| state.cooldown_until_ts), None);
    let sibling = loaded.get(&TaskKey::Vod(42)).expect("vod 42 stored");
    assert_eq!(sibling.resolve.as_ref().and_then(|state| state.ignored_until_ts), Some(now_ts + 1800));
    let stream_bundle = loaded.get(&stream_key).expect("stream key stored");
    assert_eq!(stream_bundle.probe.as_ref().and_then(|state| state.ignored_until_ts), Some(now_ts + 5400));
    let untouched_loaded = loaded.get(&TaskKey::Vod(43)).expect("untouched key stored");
    let untouched_probe = untouched_loaded.probe.as_ref().expect("untouched probe backoff kept");
    assert_eq!(untouched_probe.cooldown_until_ts, Some(now_ts + 600));
    assert_eq!(untouched_probe.ignored_until_ts, None);
}

#[test]
fn domain_ignores_survive_reload_without_cross_domain_blocking() {
    let dir = tempdir().expect("tempdir should be created");
    let path = dir.path().join("metadata_retry_state.db");
    let now_ts = chrono::Utc::now().timestamp();
    persist_queue_ignore_to_disk(&path, &TaskKey::Vod(41), RetryDomain::Probe, now_ts + 7200)
        .expect("probe ignore should persist");
    persist_queue_ignore_to_disk(&path, &TaskKey::Vod(42), RetryDomain::Resolve, now_ts + 3600)
        .expect("resolve ignore should persist");

    let loaded = load_metadata_retry_states_from_disk(&path).expect("ignore state should load");
    let reloaded = MetadataUpdateManager::new(CancellationToken::new());
    reloaded.rebuild_queue_suppressions_for_input(&Arc::from("input_domains"), &loaded, now_ts);

    let probe_only_41 = vod_task(41, ResolveReason::Probe.into());
    let resolve_41 = vod_task(41, ResolveReason::Info.into());
    assert!(reloaded.should_skip_enqueue_cached("input_domains", &probe_only_41), "probe ignore survives reload");
    assert!(
        !reloaded.should_skip_enqueue_cached("input_domains", &resolve_41),
        "probe ignore must not block resolve after reload"
    );

    let resolve_42 = vod_task(42, ResolveReason::Info.into());
    let probe_only_42 = vod_task(42, ResolveReason::Probe.into());
    assert!(reloaded.should_skip_enqueue_cached("input_domains", &resolve_42), "resolve ignore survives reload");
    assert!(
        !reloaded.should_skip_enqueue_cached("input_domains", &probe_only_42),
        "resolve ignore must not block probe after reload"
    );
}

#[test]
fn loaded_ignore_state_syncs_into_enqueue_suppressions() {
    let (tx, rx) = mpsc::channel::<TaskKey>(8);
    let worker = create_test_worker("input_sync", tx, rx, Arc::new(DashMap::new()), Arc::new(AtomicUsize::new(0)));
    let now_ts = chrono::Utc::now().timestamp();
    let key = TaskKey::Vod(41);
    let ignore_state = |until_ts| RetryState {
        attempts: 0,
        next_allowed_at_ts: 0,
        cooldown_until_ts: None,
        last_error: None,
        source_last_modified: None,
        ignored_until_ts: Some(until_ts),
    };
    let state = TaskRetryState {
        resolve: Some(ignore_state(now_ts + 3600)),
        probe: Some(ignore_state(now_ts + 7200)),
        tmdb: Some(ignore_state(now_ts + 9000)),
        updated_at_ts: now_ts,
    };
    worker.sync_enqueue_suppressions_from_retry_state(&key, &state, now_ts);

    let scoped = ScopedTaskKey::new(Arc::from("input_sync"), key.clone());
    assert_eq!(
        worker.enqueue_suppressions.get(&(scoped.clone(), RetryDomain::Resolve)).map(|entry| *entry),
        Some(now_ts + 3600)
    );
    assert_eq!(
        worker.enqueue_suppressions.get(&(scoped.clone(), RetryDomain::Probe)).map(|entry| *entry),
        Some(now_ts + 7200)
    );
    assert_eq!(worker.enqueue_suppressions.get(&(scoped, RetryDomain::Tmdb)).map(|entry| *entry), Some(now_ts + 9000));

    // An expired ignore and a plain backoff load into no suppression.
    let expired_key = TaskKey::Vod(42);
    let expired = TaskRetryState {
        resolve: Some(RetryState {
            attempts: 2,
            next_allowed_at_ts: now_ts + 600,
            cooldown_until_ts: Some(now_ts + 600),
            last_error: Some("boom".to_string()),
            source_last_modified: None,
            ignored_until_ts: Some(now_ts - 1),
        }),
        probe: None,
        tmdb: None,
        updated_at_ts: now_ts,
    };
    worker.sync_enqueue_suppressions_from_retry_state(&expired_key, &expired, now_ts);
    let scoped_expired = ScopedTaskKey::new(Arc::from("input_sync"), expired_key);
    assert!(
        worker.enqueue_suppressions.get(&(scoped_expired, RetryDomain::Resolve)).is_none(),
        "expired ignore loads into no suppression"
    );
}

#[tokio::test]
async fn probe_success_after_probe_backoff_does_not_resurrect_it() {
    let input = "input_probe_backoff";
    let key = TaskKey::Vod(41);
    let now_ts = chrono::Utc::now().timestamp();
    let backoff_until_ts = now_ts + 3600;
    let dir = tempdir().expect("tempdir should be created");
    let path = dir.path().join("metadata_retry_state.db");
    let backoff_state = TaskRetryState {
        resolve: None,
        probe: Some(RetryState {
            attempts: 3,
            next_allowed_at_ts: backoff_until_ts,
            cooldown_until_ts: Some(backoff_until_ts),
            last_error: Some("boom".to_string()),
            source_last_modified: None,
            ignored_until_ts: None,
        }),
        tmdb: None,
        updated_at_ts: now_ts,
    };
    persist_metadata_retry_state_to_disk(&path, &key, Some(&backoff_state)).expect("probe backoff should persist");

    let loaded = load_metadata_retry_states_from_disk(&path).expect("backoff state should load");
    let reloaded = MetadataUpdateManager::new(CancellationToken::new());
    reloaded.rebuild_queue_suppressions_for_input(&Arc::from(input), &loaded, now_ts);
    assert!(reloaded.enqueue_suppressions.is_empty(), "a normal probe backoff loads into no suppression map");

    // The probe then succeeds and the worker persists the cleared state.
    let (tx, rx) = mpsc::channel::<TaskKey>(8);
    let mut worker = create_test_worker(input, tx, rx, Arc::new(DashMap::new()), Arc::new(AtomicUsize::new(0)));
    worker.enqueue_suppressions = Arc::clone(&reloaded.enqueue_suppressions);
    worker.resolve_enqueue_suppressions = Arc::clone(&reloaded.resolve_enqueue_suppressions);
    worker.metadata_retry_state_path = Some(path.clone());
    worker.dirty_retry_state_keys.insert(key.clone());
    worker.persist_metadata_retry_state(&key, None).await;

    let after = load_metadata_retry_states_from_disk(&path).expect("cleared state should load");
    assert!(after.get(&key).is_none_or(|state| state.probe.is_none()), "probe success does not resurrect the backoff");
}

#[tokio::test]
async fn reloaded_resolve_ignore_suppresses_while_probe_task_pending() {
    let input = "input_resolve_ignore";
    let now_ts = chrono::Utc::now().timestamp();
    let ignore_until_ts = now_ts + 3600;
    let dir = tempdir().expect("tempdir should be created");
    let path = dir.path().join("metadata_retry_state.db");
    persist_queue_ignore_to_disk(&path, &TaskKey::Vod(41), RetryDomain::Resolve, ignore_until_ts)
        .expect("resolve ignore should persist");

    let loaded = load_metadata_retry_states_from_disk(&path).expect("ignore state should load");
    let reloaded = MetadataUpdateManager::new(CancellationToken::new());
    reloaded.rebuild_queue_suppressions_for_input(&Arc::from(input), &loaded, now_ts);
    // A probe-only task for the same key stays pending across the reload.
    // The receiver stays alive so the worker context reads as live.
    let (tx, rx) = mpsc::channel::<TaskKey>(16);
    reloaded.workers.insert(
        Arc::from(input),
        InputWorkerContext {
            worker_id: 1,
            sender: tx,
            pending_tasks: Arc::new(DashMap::new()),
            pending_task_count: Arc::new(AtomicUsize::new(0)),
        },
    );
    insert_pending(&reloaded, input, vod_task(41, ResolveReason::Probe.into()), 0);
    let _rx_keep_alive = rx;

    assert!(
        reloaded.should_skip_enqueue_cached(input, &vod_task(41, ResolveReason::Info.into())),
        "resolve ignore suppresses resolve enqueue despite the pending probe task"
    );
    assert!(
        !reloaded.should_skip_enqueue_cached(input, &vod_task(42, ResolveReason::Info.into())),
        "a different key still enqueues"
    );
}

#[tokio::test]
async fn filter_exclude_ignores_generation_bump() {
    let manager = MetadataUpdateManager::new(CancellationToken::new());
    let input = "input_excl_gen";
    let excluded = insert_pending(&manager, input, vod_task(61, ResolveReason::Info.into()), 3);
    insert_pending(&manager, input, vod_task(62, ResolveReason::Info.into()), 3);
    // A reason merge bumps the generation of the unchecked row.
    let worker_ref = manager.workers.get(input).expect("worker context exists");
    worker_ref
        .pending_tasks
        .get(&TaskKey::Vod(61))
        .expect("pending entry exists")
        .generation
        .store(4, Ordering::Relaxed);
    drop(worker_ref);

    let filter = QueueFilter { input_name: Some(input.to_string()), ..Default::default() };
    let result = manager.delete_queue_by_filter(&filter, &[excluded]).await.expect("filter delete runs");
    assert_eq!(result, QueueActionResult { matched: 1, skipped: 0 });
    assert_eq!(pending_count(&manager, input), 1, "the generation-bumped excluded row stays queued");
}

#[tokio::test]
async fn delete_and_ignore_multiple_stream_digests_of_one_input() {
    let manager = MetadataUpdateManager::new(CancellationToken::new());
    let input = "input_stream_digests";
    let url1 = "http://cdn.example/one.ts";
    let url2 = "http://cdn.example/two.ts";
    let digest_ids = |generation: u64| {
        [
            QueueEntryId {
                input_name: Arc::from(input),
                key: QueueEntryKey::StreamDigest(stream_key_digest("portal", url1)),
                generation,
            },
            QueueEntryId {
                input_name: Arc::from(input),
                key: QueueEntryKey::StreamDigest(stream_key_digest("portal", url2)),
                generation,
            },
        ]
    };

    insert_pending(&manager, input, stream_task("", url1), 3);
    insert_pending(&manager, input, stream_task("", url2), 3);
    let result = manager.delete_queue_entries(&digest_ids(3));
    assert_eq!(result, QueueActionResult { matched: 2, skipped: 0 });
    assert_eq!(pending_count(&manager, input), 0);

    insert_pending(&manager, input, stream_task("", url1), 4);
    insert_pending(&manager, input, stream_task("", url2), 4);
    let result = manager.ignore_queue_entries(&digest_ids(4)).await;
    assert_eq!(result, QueueActionResult { matched: 2, skipped: 0 });
    assert_eq!(pending_count(&manager, input), 0);
}

#[test]
fn queue_stats_count_sampling_inputs_without_pending_tasks() {
    let manager = MetadataUpdateManager::new(CancellationToken::new());
    manager.sampling_inputs.insert(Arc::from("input_sampling"), ());
    let stats = manager.queue_stats();
    assert_eq!(stats.pending_total, 1);
    assert_eq!(stats.pending_by_kind, vec![(QueueTaskKind::Sampling, 1)]);
}

#[test]
fn queue_stats_lists_distinct_pending_inputs_sorted() {
    let manager = MetadataUpdateManager::new(CancellationToken::new());
    insert_pending(&manager, "input_b", vod_task(2, ResolveReason::Info.into()), 1);
    insert_pending(&manager, "input_a", vod_task(1, ResolveReason::Info.into()), 1);
    insert_pending(&manager, "input_a", vod_task(3, ResolveReason::Info.into()), 1);
    manager.sampling_inputs.insert(Arc::from("input_sampling"), ());
    let stats = manager.queue_stats();
    assert_eq!(stats.pending_inputs, vec!["input_a".to_string(), "input_b".to_string(), "input_sampling".to_string()]);
}

#[tokio::test]
async fn list_queue_keeps_insertion_order_for_equal_enqueue_times() {
    let manager = MetadataUpdateManager::new(CancellationToken::new());
    // Vod(2) enters first, Vod(1) second, both in the same second.
    let first = insert_pending(&manager, "input_tie", vod_task(2, ResolveReason::Info.into()), 10);
    let second = insert_pending(&manager, "input_tie", vod_task(1, ResolveReason::Info.into()), 11);
    set_enqueued_at(&manager, &first, 1_700_000_000);
    set_enqueued_at(&manager, &second, 1_700_000_000);

    let page1 = manager
        .list_queue(&QueueFilter::default(), &QueuePageRequest { page: 1, page_size: 1 })
        .await
        .expect("page 1 lists");
    assert_eq!(page1.entries.iter().map(|e| e.task_key.clone()).collect::<Vec<_>>(), vec![Some(TaskKey::Vod(2))]);
    let page2 = manager
        .list_queue(&QueueFilter::default(), &QueuePageRequest { page: 2, page_size: 1 })
        .await
        .expect("page 2 lists");
    assert_eq!(page2.entries.iter().map(|e| e.task_key.clone()).collect::<Vec<_>>(), vec![Some(TaskKey::Vod(1))]);
}

#[tokio::test]
async fn pause_during_update_wait_parks_task_without_running_it() {
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    let input = "input_pause_wait";
    let key = TaskKey::Vod(41);
    let (tx, rx) = mpsc::channel::<TaskKey>(8);
    let pending = pending_with(&[(vod_task(41, ResolveReason::Info.into()), 3)]);
    let pending_count = Arc::new(AtomicUsize::new(1));
    let mut worker = create_test_worker(input, tx.clone(), rx, Arc::clone(&pending), Arc::clone(&pending_count));
    worker.queue_pause = Arc::clone(&manager.queue_pause);
    let scheduled_requeues = Arc::clone(&worker.scheduled_requeues);
    let cancel_token = worker.cancel_token.clone();
    worker.metadata_retry_loaded = true;
    worker.last_retry_state_prune_at_ts = Some(chrono::Utc::now().timestamp());
    // Hold the foreground-update gate so the worker passes the pause gate
    // and then waits before execution.
    let gate = Arc::clone(&worker.update_pause_gate);
    let write_guard = gate.write_owned().await;
    tx.try_send(key.clone()).expect("key reaches the queue channel");

    let handle = tokio::spawn(worker.run());
    for _ in 0..1000 {
        tokio::task::yield_now().await;
    }
    manager.pause_queue_global();
    drop(write_guard);

    let mut executed = false;
    for _ in 0..1000 {
        if !pending.contains_key(&key) || scheduled_requeues.contains_key(&key) {
            executed = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    cancel_token.cancel();
    handle.await.expect("worker run completes");

    assert!(!executed, "task admitted before the pause must park, not run");
    assert!(pending.contains_key(&key), "parked task stays pending");
    assert!(scheduled_requeues.is_empty(), "parked task gets no retry schedule");
}

#[tokio::test]
async fn worker_that_panics_leaves_the_list_and_a_newer_one_stays() {
    let workers = Arc::new(DashMap::new());
    let context = |worker_id| InputWorkerContext {
        worker_id,
        sender: mpsc::channel(1).0,
        pending_tasks: Arc::new(DashMap::new()),
        pending_task_count: Arc::new(AtomicUsize::new(0)),
    };
    let input: Arc<str> = Arc::from("input");
    let queue_changed = Arc::new(crate::manager::queue_view::QueueChangeSignal::new());
    for (listed, expected) in [(7, 0), (8, 1)] {
        let version = queue_changed.version();
        workers.insert(Arc::clone(&input), context(listed));
        let registration = crate::manager::task_queue::WorkerRegistration {
            workers: Arc::clone(&workers),
            input_name: Arc::clone(&input),
            worker_id: 7,
            queue_changed: Arc::clone(&queue_changed),
        };
        let task = tokio::spawn(async move {
            let _registration = registration;
            panic!("worker failed");
        });
        assert!(task.await.is_err_and(|err| err.is_panic()));
        assert_eq!(workers.len(), expected, "listed worker {listed}");
        assert_eq!(
            queue_changed.version() - version,
            u64::from(expected == 0),
            "a removed worker updates the queue view"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn an_idle_worker_ends_only_when_no_task_was_admitted_and_refuses_later_ones() {
    let (tx, rx) = mpsc::channel::<TaskKey>(4);
    let pending = Arc::new(DashMap::new());
    // One producer has reserved its place but has not queued its task yet.
    let count = Arc::new(AtomicUsize::new(1));
    let mut worker = create_test_worker("input_a", tx.clone(), rx, Arc::clone(&pending), Arc::clone(&count));
    let settings = MetadataUpdateRuntimeSettings { worker_idle_timeout_secs: 1, ..Default::default() };

    assert!(
        tokio::time::timeout(Duration::from_secs(5), worker.wait_for_runnable_task(&settings)).await.is_err(),
        "the worker stays while a task is on its way"
    );
    assert!(!tx.is_closed());

    count.store(0, Ordering::Relaxed);
    assert!(worker.wait_for_runnable_task(&settings).await.is_none());
    assert!(tx.is_closed());

    let generation = std::sync::atomic::AtomicU64::new(1);
    let task = vod_task(7, ResolveReason::Info.into());
    let result =
        MetadataUpdateManager::submit_task(tx, Arc::clone(&pending), count, "input_a", 4, &generation, task).await;
    assert!(matches!(result, super::super::task_queue::SubmitTaskResult::ChannelClosed));
    assert!(pending.is_empty());
}

#[tokio::test]
async fn run_skips_resolve_exhausted_and_recent_no_change_tasks() {
    use std::time::Instant;

    let (tx, rx) = mpsc::channel::<TaskKey>(8);
    let exhausted_task = vod_task(101, ResolveReason::Info.into());
    let recent_task = vod_task(102, ResolveReason::Info.into());
    let pending = pending_with(&[(exhausted_task, 1), (recent_task, 2)]);
    let pending_count = Arc::new(AtomicUsize::new(2));
    let mut worker = create_test_worker("input_skip", tx.clone(), rx, Arc::clone(&pending), Arc::clone(&pending_count));
    let scheduled_requeues = Arc::clone(&worker.scheduled_requeues);
    let cancel_token = worker.cancel_token.clone();

    worker.metadata_retry_loaded = true;
    worker.last_retry_state_prune_at_ts = Some(chrono::Utc::now().timestamp());
    worker.resolve_exhausted.insert(TaskKey::Vod(101), chrono::Utc::now().timestamp());
    worker.scheduled_requeues.insert(TaskKey::Vod(101), chrono::Utc::now().timestamp() + 60);
    worker.recently_completed_no_change.insert(TaskKey::Vod(102), (Instant::now(), ResolveReason::Info.into()));

    tx.try_send(TaskKey::Vod(101)).expect("send exhausted");
    tx.try_send(TaskKey::Vod(102)).expect("send recent");

    let handle = tokio::spawn(worker.run());
    tokio::time::timeout(Duration::from_secs(5), async {
        while !pending.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("tasks should be skipped");
    cancel_token.cancel();
    handle.await.expect("worker run completes");

    assert!(pending.is_empty());
    assert_eq!(pending_count.load(Ordering::Relaxed), 0);
    assert!(!scheduled_requeues.contains_key(&TaskKey::Vod(101)));
}

fn assert_retry_state_eq(actual: Option<&RetryState>, expected: Option<&RetryState>, context: &str) {
    type RetryStateTuple<'a> = (u8, i64, Option<i64>, Option<&'a str>, Option<u64>, Option<i64>);
    fn as_tuple(state: &RetryState) -> RetryStateTuple<'_> {
        (
            state.attempts,
            state.next_allowed_at_ts,
            state.cooldown_until_ts,
            state.last_error.as_deref(),
            state.source_last_modified,
            state.ignored_until_ts,
        )
    }
    assert_eq!(actual.map(as_tuple), expected.map(as_tuple), "{context}");
}

fn assert_task_retry_eq(actual: Option<&TaskRetryState>, expected: Option<&TaskRetryState>, context: &str) {
    match (actual, expected) {
        (None, None) => {}
        (Some(a), Some(e)) => {
            assert_retry_state_eq(a.resolve.as_ref(), e.resolve.as_ref(), context);
            assert_retry_state_eq(a.probe.as_ref(), e.probe.as_ref(), context);
            assert_retry_state_eq(a.tmdb.as_ref(), e.tmdb.as_ref(), context);
            assert_eq!(a.updated_at_ts, e.updated_at_ts, "{context}");
        }
        _ => panic!("{context}: actual present={}, expected present={}", actual.is_some(), expected.is_some()),
    }
}

#[tokio::test]
async fn run_handles_tmdb_unchanged_and_cooldown_branches() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("metadata_retry_state.db");
    let now_ts = chrono::Utc::now().timestamp();

    let tmdb_only_unchanged = UpdateTask::ResolveVod {
        id: ProviderIdType::Id(201),
        reason: ResolveReason::Tmdb.into(),
        delay: 0,
        source_last_modified: Some(555),
    };
    let mixed_unchanged = UpdateTask::ResolveVod {
        id: ProviderIdType::Id(202),
        reason: ResolveReason::Tmdb | ResolveReason::Probe,
        delay: 0,
        source_last_modified: Some(777),
    };
    let tmdb_cooldown_active = UpdateTask::ResolveVod {
        id: ProviderIdType::Id(203),
        reason: ResolveReason::Tmdb.into(),
        delay: 0,
        source_last_modified: Some(999),
    };
    let tmdb_cooldown_expired = UpdateTask::ResolveVod {
        id: ProviderIdType::Id(204),
        reason: ResolveReason::Tmdb.into(),
        delay: 0,
        source_last_modified: None,
    };

    let (tx, rx) = mpsc::channel::<TaskKey>(16);
    let pending = pending_with(&[
        (tmdb_only_unchanged, 1),
        (mixed_unchanged, 1),
        (tmdb_cooldown_active, 1),
        (tmdb_cooldown_expired, 1),
    ]);
    let pending_count = Arc::new(AtomicUsize::new(4));
    let mut worker =
        create_test_worker("input_tmdb_run", tx.clone(), rx, Arc::clone(&pending), Arc::clone(&pending_count));
    let scheduled_requeues = Arc::clone(&worker.scheduled_requeues);
    let cancel_token = worker.cancel_token.clone();
    worker.metadata_retry_loaded = true;
    worker.metadata_retry_state_path = Some(path.clone());
    worker.last_retry_state_prune_at_ts = Some(now_ts);

    let tmdb_entry = |cooldown_until_ts, source_last_modified| TaskRetryState {
        resolve: None,
        probe: None,
        tmdb: Some(RetryState {
            attempts: 0,
            next_allowed_at_ts: cooldown_until_ts,
            cooldown_until_ts: Some(cooldown_until_ts),
            last_error: Some("no match".to_string()),
            source_last_modified,
            ignored_until_ts: None,
        }),
        updated_at_ts: now_ts,
    };

    let state_201 = tmdb_entry(now_ts + 3600, Some(555));
    let state_202 = tmdb_entry(now_ts + 3600, Some(777));
    let state_203 = tmdb_entry(now_ts + 3600, Some(111));
    let state_204 = tmdb_entry(now_ts - 60, Some(222));

    for (id, state) in [(201, &state_201), (202, &state_202), (203, &state_203), (204, &state_204)] {
        let key = TaskKey::Vod(id);
        worker.retry_states.insert(key.clone(), state.clone());
        persist_metadata_retry_state_to_disk(&path, &key, Some(state)).expect("seed retry state on disk");
    }
    worker.tmdb_source_markers.insert(ScopedTaskKey::new(Arc::from("input_tmdb_run"), TaskKey::Vod(204)), 222);

    for id in [201, 202, 203, 204] {
        tx.try_send(TaskKey::Vod(id)).expect("send tmdb task");
    }

    let handle = tokio::spawn(worker.run());
    tokio::time::timeout(Duration::from_secs(5), async {
        while pending.contains_key(&TaskKey::Vod(201))
            || pending.contains_key(&TaskKey::Vod(203))
            || !scheduled_requeues.contains_key(&TaskKey::Vod(202))
            || !scheduled_requeues.contains_key(&TaskKey::Vod(204))
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("all tmdb tasks processed or skipped");
    cancel_token.cancel();
    handle.await.expect("worker run completes");

    let loaded = load_metadata_retry_states_from_disk(&path).expect("retry state loads");
    assert_task_retry_eq(loaded.get(&TaskKey::Vod(201)), Some(&state_201), "201 skipped state unchanged");
    assert_task_retry_eq(loaded.get(&TaskKey::Vod(203)), Some(&state_203), "203 active cooldown unchanged");

    let mixed_state = loaded.get(&TaskKey::Vod(202)).expect("mixed task executed stripped probe");
    assert_retry_state_eq(mixed_state.tmdb.as_ref(), state_202.tmdb.as_ref(), "mixed task preserved active tmdb state");
    assert_eq!(mixed_state.probe.as_ref().map(|s| s.attempts), Some(1), "tmdb was stripped leaving Probe domain");
    assert!(mixed_state.resolve.is_none(), "resolve domain must not be recorded");

    let expired_state = loaded.get(&TaskKey::Vod(204)).expect("expired tmdb cooldown cleared and executed");
    assert!(expired_state.tmdb.is_none(), "expired tmdb cooldown was cleared before execution");
    assert_eq!(
        expired_state.resolve.as_ref().map(|s| s.attempts),
        Some(1),
        "task executed in resolve domain after clearing expired tmdb"
    );
}

#[tokio::test]
async fn run_respects_active_cooldown_and_defers_retry_backoff() {
    let now_ts = chrono::Utc::now().timestamp();
    let (tx, rx) = mpsc::channel::<TaskKey>(8);
    let cooldown_task = vod_task(301, ResolveReason::Info.into());
    let backoff_task = vod_task(302, ResolveReason::Info.into());
    let pending = pending_with(&[(cooldown_task, 1), (backoff_task, 1)]);
    let pending_count = Arc::new(AtomicUsize::new(2));
    let mut worker =
        create_test_worker("input_backoff", tx.clone(), rx, Arc::clone(&pending), Arc::clone(&pending_count));
    let scheduled_requeues = Arc::clone(&worker.scheduled_requeues);
    let cancel_token = worker.cancel_token.clone();
    worker.metadata_retry_loaded = true;
    worker.last_retry_state_prune_at_ts = Some(now_ts);

    worker.retry_states.insert(
        TaskKey::Vod(301),
        TaskRetryState {
            resolve: Some(RetryState {
                attempts: 4,
                next_allowed_at_ts: now_ts + 3600,
                cooldown_until_ts: Some(now_ts + 3600),
                last_error: Some("cooldown".to_string()),
                source_last_modified: None,
                ignored_until_ts: None,
            }),
            probe: None,
            tmdb: None,
            updated_at_ts: now_ts,
        },
    );
    worker.scheduled_requeues.insert(TaskKey::Vod(301), now_ts + 30);

    let defer_until_ts = now_ts + 120;
    worker.retry_states.insert(
        TaskKey::Vod(302),
        TaskRetryState {
            resolve: Some(RetryState {
                attempts: 1,
                next_allowed_at_ts: defer_until_ts,
                cooldown_until_ts: None,
                last_error: Some("retry".to_string()),
                source_last_modified: None,
                ignored_until_ts: None,
            }),
            probe: None,
            tmdb: None,
            updated_at_ts: now_ts,
        },
    );

    tx.try_send(TaskKey::Vod(301)).expect("send cooldown");
    tx.try_send(TaskKey::Vod(302)).expect("send backoff");

    let handle = tokio::spawn(worker.run());
    tokio::time::timeout(Duration::from_secs(5), async {
        while pending.contains_key(&TaskKey::Vod(301)) || !scheduled_requeues.contains_key(&TaskKey::Vod(302)) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cooldown skipped and backoff deferred");
    cancel_token.cancel();
    handle.await.expect("worker run completes");

    assert!(!pending.contains_key(&TaskKey::Vod(301)), "cooldown task removed");
    assert!(!scheduled_requeues.contains_key(&TaskKey::Vod(301)));
    assert!(pending.contains_key(&TaskKey::Vod(302)), "backoff task stays pending");
    assert_eq!(scheduled_requeues.get(&TaskKey::Vod(302)).map(|e| *e), Some(defer_until_ts));
}

#[tokio::test]
async fn run_transient_error_releases_db_handles_and_schedules_requeue() {
    let dir = tempdir().expect("tempdir");
    let storage_dir = dir.path().display().to_string();
    let input = "input_transient";
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    let events = bind_title_test_ctx(&manager, &storage_dir, input).await;
    let mut event_rx = events.get_event_channel();
    let bound_ctx = manager.ctx.lock().await.clone().expect("bound ctx");

    // Hold playlist lock so process_task_static returns TASK_ERR_UPDATE_IN_PROGRESS.
    let playlist_permit = bound_ctx.update_guard.acquire_playlist_lock().await.expect("playlist lock");

    let db_path = dir.path().join("dummy.db");
    tuliprox_repository::BPlusTree::<u32, XtreamPlaylistItem>::new().store(&db_path).expect("store dummy db");
    let locks = tuliprox_core::utils::FileLockManager::default();

    let (tx, rx) = mpsc::channel::<TaskKey>(8);
    let task = vod_task(401, ResolveReason::Info.into());
    let pending = pending_with(&[(task, 1)]);
    let mut worker = create_test_worker(input, tx.clone(), rx, Arc::clone(&pending), Arc::new(AtomicUsize::new(1)));
    worker.bound_ctx = Some(bound_ctx);
    worker.metadata_retry_loaded = true;
    worker.last_retry_state_prune_at_ts = Some(chrono::Utc::now().timestamp());
    worker.db_handles.insert(
        XtreamCluster::Video,
        super::super::publication::DbHandle {
            _guard: locks.read_lock(&db_path).await,
            query: Arc::new(parking_lot::Mutex::new(
                tuliprox_repository::BPlusTreeQuery::try_new(&db_path).expect("open db"),
            )),
        },
    );
    let scheduled_requeues = Arc::clone(&worker.scheduled_requeues);
    let cancel_token = worker.cancel_token.clone();

    tx.try_send(TaskKey::Vod(401)).expect("send transient task");
    let handle = tokio::spawn(worker.run());

    let started = tokio::time::timeout(Duration::from_secs(5), event_rx.recv())
        .await
        .expect("started event")
        .expect("event channel");
    assert_eq!(started, shared::model::EventMessage::InputMetadataUpdatesStarted(Arc::from(input)));

    tokio::time::timeout(Duration::from_secs(5), async {
        while !scheduled_requeues.contains_key(&TaskKey::Vod(401)) || locks.try_write_lock(&db_path).await.is_err() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("transient error scheduled requeue and released db_handles");

    drop(playlist_permit);
    cancel_token.cancel();
    handle.await.expect("worker run completes");
    assert!(pending.contains_key(&TaskKey::Vod(401)));
}

#[tokio::test(start_paused = true)]
async fn run_exhausts_retries_and_emits_cycle_started_and_failed_events() {
    let dir = tempdir().expect("tempdir");
    let storage_dir = dir.path().display().to_string();
    let input = "input_exhaust";
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    let events = bind_title_test_ctx(&manager, &storage_dir, input).await;
    let mut event_rx = events.get_event_channel();
    let bound_ctx = manager.ctx.lock().await.clone().expect("bound ctx");
    let settings = MetadataUpdateRuntimeSettings::from_ctx(Some(&bound_ctx));
    let now_ts = chrono::Utc::now().timestamp();

    let (tx, rx) = mpsc::channel::<TaskKey>(8);
    let task = vod_task(501, ResolveReason::Info.into());
    let pending = pending_with(&[(task, 1)]);
    let pending_count = Arc::new(AtomicUsize::new(1));
    let mut worker = create_test_worker(input, tx.clone(), rx, Arc::clone(&pending), Arc::clone(&pending_count));
    worker.bound_ctx = Some(bound_ctx);
    worker.metadata_retry_loaded = true;
    worker.last_retry_state_prune_at_ts = Some(now_ts);
    // Pre-seed attempts to max_attempts_resolve - 1 so one failure exhausts retries.
    worker.retry_states.insert(
        TaskKey::Vod(501),
        TaskRetryState {
            resolve: Some(RetryState {
                attempts: settings.max_attempts_resolve.saturating_sub(1),
                next_allowed_at_ts: 0,
                cooldown_until_ts: None,
                last_error: None,
                source_last_modified: None,
                ignored_until_ts: None,
            }),
            probe: None,
            tmdb: None,
            updated_at_ts: now_ts,
        },
    );

    tx.try_send(TaskKey::Vod(501)).expect("send failing task");
    let handle = tokio::spawn(worker.run());

    let started = tokio::time::timeout(Duration::from_secs(5), event_rx.recv())
        .await
        .expect("started event")
        .expect("event channel");
    assert_eq!(started, shared::model::EventMessage::InputMetadataUpdatesStarted(Arc::from(input)));

    let failed = tokio::time::timeout(Duration::from_secs(5), event_rx.recv())
        .await
        .expect("failed event")
        .expect("event channel");
    match failed {
        shared::model::EventMessage::InputMetadataUpdatesFailed(info) => {
            assert_eq!(info.input.as_ref(), input);
            assert_eq!(info.failed_tasks, 1);
            assert!(!info.had_changes);
            assert_eq!(info.last_error.as_deref(), Some("Failed to build info URL"));
        }
        other => panic!("expected InputMetadataUpdatesFailed, got {other:?}"),
    }

    // Advance past idle timeout so worker exits cleanly.
    tokio::time::advance(Duration::from_secs(settings.worker_idle_timeout_secs + 5)).await;
    handle.await.expect("worker run completes");
    assert!(pending.is_empty());
}

fn expired_retry_state(now_ts: i64, reason: &str) -> RetryState {
    RetryState {
        attempts: 3,
        next_allowed_at_ts: now_ts - 60,
        cooldown_until_ts: Some(now_ts - 60),
        last_error: Some(reason.to_string()),
        source_last_modified: None,
        ignored_until_ts: None,
    }
}

#[tokio::test]
async fn run_persists_cleared_cooldown_after_no_change_and_transient_error() {
    let dir = tempdir().expect("tempdir");
    let storage_dir = dir.path().display().to_string();
    let db_path = dir.path().join("metadata_retry_state.db");
    let now_ts = chrono::Utc::now().timestamp();

    // 1. Expired resolve cooldown clears before SkipVod NoChange success.
    let input_ok = "input_clear_nochange";
    let manager = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    let _events = bind_test_ctx_with_input(
        &manager,
        &storage_dir,
        tuliprox_core::model::ConfigInput {
            id: 1,
            name: Arc::from(input_ok),
            enabled: true,
            options: Some(tuliprox_core::model::ConfigInputOptions {
                flags: tuliprox_core::model::ConfigInputFlags::SkipVod.into(),
                ..tuliprox_core::model::ConfigInputOptions::defaults().clone()
            }),
            ..tuliprox_core::model::ConfigInput::default()
        },
    )
    .await;
    let bound_ok = manager.ctx.lock().await.clone().expect("bound ctx");
    let (tx, rx) = mpsc::channel::<TaskKey>(8);
    let pending = pending_with(&[(vod_task(601, ResolveReason::Info.into()), 1)]);
    let mut worker = create_test_worker(input_ok, tx.clone(), rx, Arc::clone(&pending), Arc::new(AtomicUsize::new(1)));
    let cancel_token = worker.cancel_token.clone();
    worker.bound_ctx = Some(bound_ok);
    worker.metadata_retry_loaded = true;
    worker.metadata_retry_state_path = Some(db_path.clone());
    worker.last_retry_state_prune_at_ts = Some(now_ts);
    let state_601 = TaskRetryState {
        resolve: Some(expired_retry_state(now_ts, "no metadata")),
        probe: None,
        tmdb: None,
        updated_at_ts: now_ts,
    };
    worker.retry_states.insert(TaskKey::Vod(601), state_601.clone());
    persist_metadata_retry_state_to_disk(&db_path, &TaskKey::Vod(601), Some(&state_601)).expect("seed 601");
    tx.try_send(TaskKey::Vod(601)).expect("send 601");
    let handle = tokio::spawn(worker.run());
    tokio::time::timeout(Duration::from_secs(5), async {
        while !pending.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("601 finished");
    cancel_token.cancel();
    handle.await.expect("worker stopped");
    let loaded = load_metadata_retry_states_from_disk(&db_path).expect("load db");
    assert!(!loaded.contains_key(&TaskKey::Vod(601)), "cleared resolve cooldown must not remain on disk");

    // 2. Expired resolve cooldown clears before transient error defers task.
    let input_err = "input_clear_transient";
    let manager_err = Arc::new(MetadataUpdateManager::new(CancellationToken::new()));
    let _events_err = bind_title_test_ctx(&manager_err, &storage_dir, input_err).await;
    let bound_err = manager_err.ctx.lock().await.clone().expect("bound err ctx");
    let _permit = bound_err.update_guard.acquire_playlist_lock().await.expect("playlist lock");
    let (tx2, rx2) = mpsc::channel::<TaskKey>(8);
    let pending2 = pending_with(&[(vod_task(602, ResolveReason::Info.into()), 1)]);
    let mut worker2 =
        create_test_worker(input_err, tx2.clone(), rx2, Arc::clone(&pending2), Arc::new(AtomicUsize::new(1)));
    let requeues2 = Arc::clone(&worker2.scheduled_requeues);
    let cancel2 = worker2.cancel_token.clone();
    worker2.bound_ctx = Some(bound_err);
    worker2.metadata_retry_loaded = true;
    worker2.metadata_retry_state_path = Some(db_path.clone());
    worker2.last_retry_state_prune_at_ts = Some(now_ts);
    let state_602 = TaskRetryState {
        resolve: Some(expired_retry_state(now_ts, "no metadata")),
        probe: None,
        tmdb: None,
        updated_at_ts: now_ts,
    };
    worker2.retry_states.insert(TaskKey::Vod(602), state_602.clone());
    persist_metadata_retry_state_to_disk(&db_path, &TaskKey::Vod(602), Some(&state_602)).expect("seed 602");
    tx2.try_send(TaskKey::Vod(602)).expect("send 602");
    let handle2 = tokio::spawn(worker2.run());
    tokio::time::timeout(Duration::from_secs(5), async {
        while !requeues2.contains_key(&TaskKey::Vod(602)) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("602 deferred on transient error");
    cancel2.cancel();
    handle2.await.expect("worker2 stopped");
    let loaded2 = load_metadata_retry_states_from_disk(&db_path).expect("load db 2");
    assert!(!loaded2.contains_key(&TaskKey::Vod(602)), "cleared resolve cooldown must be deleted on transient error");
}

#[tokio::test]
async fn run_persists_cleared_tmdb_state_before_defer_skip_and_live_ignore() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("metadata_retry_state.db");
    let now_ts = chrono::Utc::now().timestamp();
    let input = "input_clear_defer";

    let task_701 = vod_task(701, ResolveReason::Info | ResolveReason::Tmdb);
    let task_702 = vod_task(702, ResolveReason::Info | ResolveReason::Tmdb);
    let task_703 = vod_task(703, ResolveReason::Info | ResolveReason::Tmdb);
    let (tx, rx) = mpsc::channel::<TaskKey>(16);
    let pending = pending_with(&[(task_701, 1), (task_702, 1), (task_703, 1)]);
    let mut worker = create_test_worker(input, tx.clone(), rx, Arc::clone(&pending), Arc::new(AtomicUsize::new(3)));
    let requeues = Arc::clone(&worker.scheduled_requeues);
    let cancel_token = worker.cancel_token.clone();
    worker.metadata_retry_loaded = true;
    worker.metadata_retry_state_path = Some(db_path.clone());
    worker.last_retry_state_prune_at_ts = Some(now_ts);

    let expired_tmdb = expired_retry_state(now_ts, "no match");
    let state_701 =
        TaskRetryState { resolve: None, probe: None, tmdb: Some(expired_tmdb.clone()), updated_at_ts: now_ts };
    let resolve_backoff = RetryState {
        attempts: 1,
        next_allowed_at_ts: now_ts + 120,
        cooldown_until_ts: None,
        last_error: Some("retry".to_string()),
        source_last_modified: None,
        ignored_until_ts: None,
    };
    let state_702 = TaskRetryState {
        resolve: Some(resolve_backoff.clone()),
        probe: None,
        tmdb: Some(expired_tmdb.clone()),
        updated_at_ts: now_ts,
    };
    let resolve_ignored = RetryState {
        attempts: 1,
        next_allowed_at_ts: now_ts + 3600,
        cooldown_until_ts: None,
        last_error: None,
        source_last_modified: None,
        ignored_until_ts: Some(now_ts + 3600),
    };
    let state_703 = TaskRetryState {
        resolve: Some(resolve_ignored.clone()),
        probe: None,
        tmdb: Some(expired_tmdb),
        updated_at_ts: now_ts,
    };

    for (id, state) in [(701, &state_701), (702, &state_702), (703, &state_703)] {
        let key = TaskKey::Vod(id);
        worker.retry_states.insert(key.clone(), state.clone());
        persist_metadata_retry_state_to_disk(&db_path, &key, Some(state)).expect("seed state on disk");
    }
    worker
        .enqueue_suppressions
        .insert((ScopedTaskKey::new(Arc::from(input), TaskKey::Vod(701)), RetryDomain::Resolve), now_ts + 3600);

    for id in [701, 702, 703] {
        tx.try_send(TaskKey::Vod(id)).expect("send task");
    }

    let handle = tokio::spawn(worker.run());
    tokio::time::timeout(Duration::from_secs(5), async {
        while pending.contains_key(&TaskKey::Vod(701))
            || pending.contains_key(&TaskKey::Vod(703))
            || !requeues.contains_key(&TaskKey::Vod(702))
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("live-ignore, backoff defer, and persisted ignore handled");
    cancel_token.cancel();
    handle.await.expect("worker stopped");

    let loaded = load_metadata_retry_states_from_disk(&db_path).expect("load db");
    let expected_701_resolve = RetryState { ignored_until_ts: Some(now_ts + 3600), ..RetryState::new() };
    let loaded_701 = loaded.get(&TaskKey::Vod(701)).expect("701 live ignore persisted on disk");
    assert!(loaded_701.tmdb.is_none(), "expired tmdb must clear on live-ignore skip");
    assert_retry_state_eq(loaded_701.resolve.as_ref(), Some(&expected_701_resolve), "701 live ignore persisted");
    let loaded_702 = loaded.get(&TaskKey::Vod(702)).expect("702 backoff state stays on disk");
    assert!(loaded_702.tmdb.is_none(), "expired tmdb must clear on retry backoff defer");
    assert_retry_state_eq(loaded_702.resolve.as_ref(), Some(&resolve_backoff), "702 resolve backoff preserved");
    let loaded_703 = loaded.get(&TaskKey::Vod(703)).expect("703 persisted ignore stays on disk");
    assert!(loaded_703.tmdb.is_none(), "expired tmdb must clear on persisted ignore skip");
    assert_retry_state_eq(loaded_703.resolve.as_ref(), Some(&resolve_ignored), "703 resolve ignore preserved");
}
