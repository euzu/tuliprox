#[cfg(unix)]
use super::ConcurrentLiveFixture;
use super::{
    app_config_with_listener, counting_ffmpeg, ensure_recording_worker_running, scheduled_task, test_http_clients,
};
use crate::recording::{
    recording_capacity::{stub::StubCapacity, RecordingCapacityPort},
    recording_queue::RecordingQueue,
};
use shared::model::{NoopSink, RecordingKind, RecordingTaskState};
#[cfg(unix)]
use std::sync::atomic::Ordering;
use std::{path::Path, sync::Arc, time::Duration};
use tuliprox_core::model::RecordingConfig;

#[cfg(unix)]
#[tokio::test]
async fn live_workers_respect_capacity_and_start_waiting_recordings_when_a_slot_is_released(
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = ConcurrentLiveFixture::new(4, 2).await?;
    fixture.start().await?;
    let running = fixture.wait_for_running(2).await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while fixture.queue.slot_waiters.snapshots().len() != 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert_eq!(fixture.capacity.in_use.load(Ordering::SeqCst), 2);
    fixture.queue.cancel_requested(&running[0]).await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let now_running = fixture.wait_for_running(2).await?;
            if now_running.iter().any(|uuid| !running.contains(uuid)) {
                break Ok::<_, tokio::time::error::Elapsed>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    assert_eq!(fixture.capacity.peak.load(Ordering::SeqCst), 2);
    assert!(fixture
        .queue
        .active
        .read()
        .await
        .iter()
        .any(|task| task.uuid == running[1] && task.state == RecordingTaskState::Running));
    fixture.stop_all(4).await?;
    assert!(fixture.queue.finished.read().await.iter().all(|task| task.to_view(true).is_terminal()));
    assert!(fixture.queue.slot_waiters.snapshots().is_empty());
    Ok(())
}

#[tokio::test]
async fn live_timeout_keeps_the_transfer_cause_without_claiming_the_window_expired(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let queue = Arc::new(RecordingQueue::new_persistent(dir.path(), dir.path())?);
    let mut capture = scheduled_task(RecordingKind::Live, chrono::Utc::now().timestamp(), 300);
    capture.recording.source.virtual_id = "42".to_string();
    capture.file_dir = dir.path().to_path_buf();
    capture.file_path = dir.path().join("capture.ts");
    capture.state = RecordingTaskState::Queued;
    capture.input_name = Some(Arc::from("provider"));
    let persisted = RecordingQueue::to_persisted(&capture);
    crate::recording::recording_queue::mutate(&queue, move |candidate| {
        candidate.queue.push(persisted.clone());
        Ok(())
    })
    .await?;
    let script = counting_ffmpeg(dir.path(), &dir.path().join("spawns.log"));
    crate::recording::write_test_script(
        &script,
        "#!/bin/sh\necho 'Error opening input files: Operation timed out' >&2\nexit 1\n",
    );
    let stub = StubCapacity::with_room();
    let capacity: Arc<dyn RecordingCapacityPort> = Arc::clone(&stub) as Arc<dyn RecordingCapacityPort>;
    ensure_recording_worker_running(
        &app_config_with_listener(),
        &test_http_clients(),
        &RecordingConfig::from(&shared::model::RecordingConfigDto { enabled: true, ..Default::default() }),
        &queue,
        &NoopSink,
        &capacity,
        &script,
    )
    .await?;
    let settled = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(task) = queue.finished.read().await.first().cloned() {
                break task;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert_eq!(settled.state, RecordingTaskState::Failed);
    let error = settled.error.as_deref().ok_or("missing transfer cause")?;
    assert!(error.contains("Error opening input files: Operation timed out"), "{error}");
    assert!(!error.contains("window has moved on"), "{error}");
    assert_eq!(settled.retry_attempts, 1);
    assert_eq!(settled.recording.reserved_bytes, 0);
    assert_eq!(stub.acquire_count(), 1);
    assert_eq!(stub.release_count(), 1);
    assert!(queue.active.read().await.is_empty());
    assert_eq!(queue.finished.read().await.len(), 1);
    Ok(())
}

#[tokio::test]
async fn idle_scheduler_does_not_snapshot_recording_history() -> Result<(), Box<dyn std::error::Error>> {
    let queue = Arc::new(RecordingQueue::new());
    let history = queue.finished.write().await;
    let capacity: Arc<dyn RecordingCapacityPort> = StubCapacity::with_room();
    let config = RecordingConfig::from(&shared::model::RecordingConfigDto::default());
    tokio::time::timeout(Duration::from_millis(200), async {
        queue.promote_due_scheduled_now().await;
        ensure_recording_worker_running(
            &app_config_with_listener(),
            &test_http_clients(),
            &config,
            &queue,
            &NoopSink,
            &capacity,
            Path::new("unused"),
        )
        .await
    })
    .await??;
    drop(history);
    Ok(())
}

#[tokio::test]
async fn two_clips_of_different_media_never_receive_each_others_progress() {
    let queue = RecordingQueue::new();
    let mut clip_1 = scheduled_task(RecordingKind::Live, 1000, 1000);
    clip_1.uuid = "clip-1".to_string();
    clip_1.state = RecordingTaskState::Running;
    clip_1.media_identity = Some("media-1".to_string());
    clip_1.clip = Some(tuliprox_repository::recording_repository::RecordingClip {
        start_ts: 1000,
        end_ts: 2000,
        start_offset: None,
        end_offset: None,
        header_bytes: None,
    });

    let mut clip_2 = scheduled_task(RecordingKind::Live, 1000, 1000);
    clip_2.uuid = "clip-2".to_string();
    clip_2.state = RecordingTaskState::Running;
    clip_2.media_identity = Some("media-2".to_string());
    clip_2.clip = Some(tuliprox_repository::recording_repository::RecordingClip {
        start_ts: 1000,
        end_ts: 2000,
        start_offset: None,
        end_offset: None,
        header_bytes: None,
    });

    queue.active.write().await.push(clip_1);
    queue.active.write().await.push(clip_2);

    // Call update_active_download_for_worker with worker_uuid "worker-x"
    let updated = super::super::update_active_download_for_worker(&queue.active, "worker-x", |task| {
        task.size = 12345;
        true
    })
    .await;
    assert!(!updated, "unknown worker uuid must not update any clip");

    // Neither clip received progress
    let active = queue.active.read().await;
    let c1 = active.iter().find(|t| t.uuid == "clip-1").unwrap();
    assert_eq!(c1.size, 0);
    let c2 = active.iter().find(|t| t.uuid == "clip-2").unwrap();
    assert_eq!(c2.size, 0);
    drop(active);

    // Updating specifically clip-2 updates ONLY clip-2, not clip-1
    let updated2 = super::super::update_active_download_for_worker(&queue.active, "clip-2", |task| {
        task.size = 9999;
        true
    })
    .await;
    assert!(updated2);

    let active = queue.active.read().await;
    let c1 = active.iter().find(|t| t.uuid == "clip-1").unwrap();
    assert_eq!(c1.size, 0);
    let c2 = active.iter().find(|t| t.uuid == "clip-2").unwrap();
    assert_eq!(c2.size, 9999);
}

#[derive(Clone, Default)]
struct FinishedEventsSink(Arc<std::sync::Mutex<Vec<(String, shared::model::RecordingFinishedState)>>>);

impl shared::model::EventSink for FinishedEventsSink {
    fn emit(&self, event: shared::model::EventMessage) {
        if let shared::model::EventMessage::RecordingFinished { id, state, .. } = event {
            self.0.lock().unwrap().push((id, state));
        }
    }
}

#[tokio::test]
async fn pre_start_failure_window_closed_emits_recording_finished_failed_event(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let queue = Arc::new(RecordingQueue::new_persistent(dir.path(), dir.path())?);
    let mut capture = scheduled_task(RecordingKind::Live, chrono::Utc::now().timestamp() - 200, 100);
    capture.recording.source.virtual_id = "42".to_string();
    capture.file_dir = dir.path().to_path_buf();
    capture.file_path = dir.path().join("capture.ts");
    capture.state = RecordingTaskState::Queued;
    capture.input_name = Some(Arc::from("provider"));
    let persisted = RecordingQueue::to_persisted(&capture);
    crate::recording::recording_queue::mutate(&queue, move |candidate| {
        candidate.queue.push(persisted.clone());
        Ok(())
    })
    .await?;
    let script = counting_ffmpeg(dir.path(), &dir.path().join("spawns.log"));
    let stub = StubCapacity::full();
    let capacity: Arc<dyn RecordingCapacityPort> = stub;
    let events = FinishedEventsSink::default();
    ensure_recording_worker_running(
        &app_config_with_listener(),
        &test_http_clients(),
        &RecordingConfig::from(&shared::model::RecordingConfigDto { enabled: true, ..Default::default() }),
        &queue,
        &events,
        &capacity,
        &script,
    )
    .await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while queue.finished.read().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let emitted = events.0.lock().unwrap().clone();
    assert_eq!(emitted.len(), 1, "expected exactly one RecordingFinished event, got {emitted:?}");
    assert_eq!(emitted[0].1, shared::model::RecordingFinishedState::Failed);
    Ok(())
}

#[tokio::test]
async fn pre_start_failure_maintenance_emits_recording_finished_failed_event() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempfile::tempdir()?;
    let queue = Arc::new(RecordingQueue::new_persistent(dir.path(), dir.path())?);
    let mut capture = scheduled_task(RecordingKind::Live, chrono::Utc::now().timestamp(), 300);
    capture.recording.source.virtual_id = "42".to_string();
    capture.file_dir = dir.path().to_path_buf();
    capture.file_path = dir.path().join("capture.ts");
    capture.state = RecordingTaskState::Queued;
    capture.input_name = Some(Arc::from("provider"));
    let persisted = RecordingQueue::to_persisted(&capture);
    crate::recording::recording_queue::mutate(&queue, move |candidate| {
        candidate.queue.push(persisted.clone());
        Ok(())
    })
    .await?;
    let script = counting_ffmpeg(dir.path(), &dir.path().join("spawns.log"));
    let stub = StubCapacity::with_room();
    stub.set_maintenance("provider", true);
    let capacity: Arc<dyn RecordingCapacityPort> = stub;
    let events = FinishedEventsSink::default();
    ensure_recording_worker_running(
        &app_config_with_listener(),
        &test_http_clients(),
        &RecordingConfig::from(&shared::model::RecordingConfigDto { enabled: true, ..Default::default() }),
        &queue,
        &events,
        &capacity,
        &script,
    )
    .await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while queue.finished.read().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let emitted = events.0.lock().unwrap().clone();
    assert_eq!(emitted.len(), 1, "expected exactly one RecordingFinished event, got {emitted:?}");
    assert_eq!(emitted[0].1, shared::model::RecordingFinishedState::Failed);
    Ok(())
}

#[tokio::test]
async fn pre_start_failure_refused_before_start_emits_recording_finished_failed_event(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let queue = Arc::new(RecordingQueue::new_persistent(dir.path(), dir.path())?);
    let mut capture = scheduled_task(RecordingKind::Live, chrono::Utc::now().timestamp(), 300);
    capture.recording.source.virtual_id = "42".to_string();
    capture.file_dir = dir.path().to_path_buf();
    capture.file_path = dir.path().join("capture.ts");
    capture.state = RecordingTaskState::Queued;
    capture.input_name = Some(Arc::from("provider"));
    capture.recording.reserved_bytes = 1_000_000;
    let persisted = RecordingQueue::to_persisted(&capture);
    crate::recording::recording_queue::mutate(&queue, move |candidate| {
        candidate.queue.push(persisted.clone());
        Ok(())
    })
    .await?;
    let script = counting_ffmpeg(dir.path(), &dir.path().join("spawns.log"));
    let stub = StubCapacity::with_room();
    let capacity: Arc<dyn RecordingCapacityPort> = stub;
    let events = FinishedEventsSink::default();
    let app_config = app_config_with_listener();
    let mut config = (*app_config.config.load_full()).clone();
    let rec_cfg = RecordingConfig::from(&shared::model::RecordingConfigDto {
        enabled: true,
        directory: Some(dir.path().display().to_string()),
        quota: Some(shared::model::RecordingQuotaConfigDto {
            default_private: Some(shared::model::ByteSize::new("10")),
            per_user: std::collections::HashMap::new(),
            shared: None,
        }),
        ..Default::default()
    });
    config.video = Some(tuliprox_core::model::VideoConfig {
        extensions: Vec::new(),
        web_search: None,
        recording: Some(rec_cfg.clone()),
    });
    app_config.config.store(Arc::new(config));
    ensure_recording_worker_running(&app_config, &test_http_clients(), &rec_cfg, &queue, &events, &capacity, &script)
        .await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while queue.finished.read().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let emitted = events.0.lock().unwrap().clone();
    assert_eq!(emitted.len(), 1, "expected exactly one RecordingFinished event, got {emitted:?}");
    assert_eq!(emitted[0].1, shared::model::RecordingFinishedState::Failed);
    Ok(())
}

#[tokio::test]
async fn execution_failure_emits_recording_finished_failed_event_exactly_once() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempfile::tempdir()?;
    let queue = Arc::new(RecordingQueue::new_persistent(dir.path(), dir.path())?);
    let mut capture = scheduled_task(RecordingKind::Live, chrono::Utc::now().timestamp(), 300);
    capture.recording.source.virtual_id = "42".to_string();
    capture.file_dir = dir.path().to_path_buf();
    capture.file_path = dir.path().join("capture.ts");
    capture.state = RecordingTaskState::Queued;
    capture.input_name = Some(Arc::from("provider"));
    let persisted = RecordingQueue::to_persisted(&capture);
    crate::recording::recording_queue::mutate(&queue, move |candidate| {
        candidate.queue.push(persisted.clone());
        Ok(())
    })
    .await?;
    let script = counting_ffmpeg(dir.path(), &dir.path().join("spawns.log"));
    crate::recording::write_test_script(&script, "#!/bin/sh\nexit 1\n");
    let stub = StubCapacity::with_room();
    let capacity: Arc<dyn RecordingCapacityPort> = stub;
    let events = FinishedEventsSink::default();
    ensure_recording_worker_running(
        &app_config_with_listener(),
        &test_http_clients(),
        &RecordingConfig::from(&shared::model::RecordingConfigDto { enabled: true, ..Default::default() }),
        &queue,
        &events,
        &capacity,
        &script,
    )
    .await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while queue.finished.read().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let emitted = events.0.lock().unwrap().clone();
    assert_eq!(emitted.len(), 1, "expected exactly one RecordingFinished event, got {emitted:?}");
    assert_eq!(emitted[0].1, shared::model::RecordingFinishedState::Failed);
    Ok(())
}

#[tokio::test]
async fn normal_completion_emits_recording_finished_completed_event_exactly_once(
) -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let queue = Arc::new(RecordingQueue::new_persistent(dir.path(), dir.path())?);
    let mut capture = scheduled_task(RecordingKind::Live, chrono::Utc::now().timestamp(), 300);
    capture.recording.source.virtual_id = "42".to_string();
    capture.file_dir = dir.path().to_path_buf();
    capture.file_path = dir.path().join("capture.ts");
    capture.state = RecordingTaskState::Queued;
    capture.input_name = Some(Arc::from("provider"));
    let persisted = RecordingQueue::to_persisted(&capture);
    crate::recording::recording_queue::mutate(&queue, move |candidate| {
        candidate.queue.push(persisted.clone());
        Ok(())
    })
    .await?;
    let script = counting_ffmpeg(dir.path(), &dir.path().join("spawns.log"));
    crate::recording::write_test_script(
        &script,
        "#!/bin/sh\nfor arg in \"$@\"; do output=\"$arg\"; done\nprintf recorded > \"$output\"\nexit 0\n",
    );
    let stub = StubCapacity::with_room();
    let capacity: Arc<dyn RecordingCapacityPort> = stub;
    let events = FinishedEventsSink::default();
    ensure_recording_worker_running(
        &app_config_with_listener(),
        &test_http_clients(),
        &RecordingConfig::from(&shared::model::RecordingConfigDto { enabled: true, ..Default::default() }),
        &queue,
        &events,
        &capacity,
        &script,
    )
    .await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while queue.finished.read().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let emitted = events.0.lock().unwrap().clone();
    assert_eq!(emitted.len(), 1, "expected exactly one RecordingFinished event, got {emitted:?}");
    assert_eq!(emitted[0].1, shared::model::RecordingFinishedState::Completed);
    Ok(())
}

#[tokio::test]
async fn capacity_wait_answers_cancel_pause_and_restart_controls() -> Result<(), Box<dyn std::error::Error>> {
    use crate::recording::recording_queue::RecordingControl;

    for (control_name, expected_state) in [
        ("cancel", RecordingTaskState::Cancelled),
        ("pause", RecordingTaskState::Paused),
        ("restart", RecordingTaskState::WaitingForCapacity),
    ] {
        let dir = tempfile::tempdir()?;
        let queue = Arc::new(RecordingQueue::new_persistent(dir.path(), dir.path())?);
        let kind = if control_name == "pause" { RecordingKind::Vod } else { RecordingKind::Live };
        let mut capture = scheduled_task(kind, chrono::Utc::now().timestamp(), 300);
        capture.uuid = format!("wait-{control_name}");
        capture.file_dir = dir.path().to_path_buf();
        capture.file_path = dir.path().join("capture.ts");
        capture.state = RecordingTaskState::Queued;
        capture.input_name = Some(Arc::from("provider"));
        let persisted = RecordingQueue::to_persisted(&capture);
        crate::recording::recording_queue::mutate(&queue, move |candidate| {
            candidate.queue.push(persisted.clone());
            Ok(())
        })
        .await?;

        let script = counting_ffmpeg(dir.path(), &dir.path().join("spawns.log"));
        let capacity: Arc<dyn RecordingCapacityPort> = StubCapacity::full();
        ensure_recording_worker_running(
            &app_config_with_listener(),
            &test_http_clients(),
            &RecordingConfig::from(&shared::model::RecordingConfigDto { enabled: true, ..Default::default() }),
            &queue,
            &NoopSink,
            &capacity,
            &script,
        )
        .await?;

        tokio::time::timeout(Duration::from_secs(5), async {
            while !queue
                .active
                .read()
                .await
                .iter()
                .any(|task| task.uuid == capture.uuid && task.state == RecordingTaskState::WaitingForCapacity)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;

        match control_name {
            "cancel" => {
                queue.cancel_requested(&capture.uuid).await?;
                tokio::time::timeout(Duration::from_secs(5), async {
                    while queue.finished.read().await.is_empty() || queue.workers_running().await {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await?;
                assert_eq!(queue.finished.read().await[0].state, expected_state);
            }
            "pause" => {
                queue.pause_active(&capture.uuid).await?;
                tokio::time::timeout(Duration::from_secs(5), async {
                    while queue.workers_running().await {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await?;
                let active = queue.active.read().await;
                assert_eq!(active.len(), 1);
                assert_eq!(active[0].state, expected_state);
                assert!(active[0].paused);
            }
            "restart" => {
                *queue.worker(&capture.uuid).control_signal.write().await = RecordingControl::Restart;
                queue.worker(&capture.uuid).control_notify.notify_waiters();
                tokio::time::timeout(Duration::from_secs(5), async {
                    while queue.workers_running().await
                        || !queue.active.read().await.iter().any(|t| {
                            t.uuid == capture.uuid
                                && t.error.as_deref() == Some("Reloading download service configuration")
                        })
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await?;
                let active = queue.active.read().await;
                assert_eq!(active[0].state, expected_state);
                assert_eq!(*queue.worker(&capture.uuid).control_signal.read().await, RecordingControl::None);
            }
            _ => unreachable!(),
        }
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn active_live_restart_exits_worker_and_requeues() -> Result<(), Box<dyn std::error::Error>> {
    use crate::recording::recording_queue::RecordingControl;

    let dir = tempfile::tempdir()?;
    let queue = Arc::new(RecordingQueue::new_persistent(dir.path(), dir.path())?);
    let mut capture = scheduled_task(RecordingKind::Live, chrono::Utc::now().timestamp(), 300);
    capture.uuid = "active-restart".to_string();
    capture.recording.source.virtual_id = "42".to_string();
    capture.file_dir = dir.path().to_path_buf();
    capture.file_path = dir.path().join("capture.ts");
    capture.state = RecordingTaskState::Queued;
    capture.input_name = Some(Arc::from("provider"));
    let persisted = RecordingQueue::to_persisted(&capture);
    crate::recording::recording_queue::mutate(&queue, move |candidate| {
        candidate.queue.push(persisted.clone());
        Ok(())
    })
    .await?;

    let script = counting_ffmpeg(dir.path(), &dir.path().join("spawns.log"));
    crate::recording::write_test_script(
        &script,
        "#!/bin/sh\nfor arg in \"$@\"; do output=\"$arg\"; done\ntouch \"$output.ready\"\nwhile :; do sleep 1; done\n",
    );
    let stub = StubCapacity::with_room();
    let capacity: Arc<dyn RecordingCapacityPort> = stub.clone();
    ensure_recording_worker_running(
        &app_config_with_listener(),
        &test_http_clients(),
        &RecordingConfig::from(&shared::model::RecordingConfigDto { enabled: true, ..Default::default() }),
        &queue,
        &NoopSink,
        &capacity,
        &script,
    )
    .await?;

    tokio::time::timeout(Duration::from_secs(5), async {
        while !dir.path().join("capture.ts.partial.ready").exists()
            || !queue
                .active
                .read()
                .await
                .iter()
                .any(|task| task.uuid == capture.uuid && task.state == RecordingTaskState::Running)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;

    *queue.worker(&capture.uuid).control_signal.write().await = RecordingControl::Restart;
    queue.worker(&capture.uuid).control_notify.notify_waiters();
    tokio::time::timeout(Duration::from_secs(5), async {
        while queue.workers_running().await
            || !queue
                .active
                .read()
                .await
                .iter()
                .any(|t| t.uuid == capture.uuid && t.state == RecordingTaskState::WaitingForCapacity)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let active = queue.active.read().await;
    assert_eq!(active[0].state, RecordingTaskState::WaitingForCapacity);
    assert_eq!(active[0].error.as_deref(), Some("Reloading download service configuration"));
    assert_eq!(*queue.worker(&capture.uuid).control_signal.read().await, RecordingControl::None);
    assert_eq!(stub.release_count(), 1);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn active_vod_pause_exits_worker_cleanly() -> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::AsyncWriteExt;

    let dir = tempfile::tempdir()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let (_drop_tx, drop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        let _ = super::read_request(&mut socket).await?;
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n0123").await?;
        let _ = started_tx.send(());
        let _ = drop_rx.await;
        Ok::<_, std::io::Error>(())
    });

    let app_config = app_config_with_listener();
    let mut config = (*app_config.config.load_full()).clone();
    config.api.port = port;
    app_config.config.store(Arc::new(config));

    let queue = Arc::new(RecordingQueue::new_persistent(dir.path(), dir.path())?);
    let mut transfer = scheduled_task(RecordingKind::Vod, chrono::Utc::now().timestamp(), 300);
    transfer.uuid = "active-pause".to_string();
    transfer.recording.source.virtual_id = "42".to_string();
    transfer.file_dir = dir.path().to_path_buf();
    transfer.file_path = dir.path().join("pause.mp4");
    transfer.state = RecordingTaskState::Queued;
    transfer.input_name = Some(Arc::from("provider"));
    let persisted = RecordingQueue::to_persisted(&transfer);
    crate::recording::recording_queue::mutate(&queue, move |candidate| {
        candidate.queue.push(persisted.clone());
        Ok(())
    })
    .await?;

    let stub = StubCapacity::with_room();
    let capacity: Arc<dyn RecordingCapacityPort> = stub.clone();
    ensure_recording_worker_running(
        &app_config,
        &test_http_clients(),
        &RecordingConfig::from(&shared::model::RecordingConfigDto { enabled: true, ..Default::default() }),
        &queue,
        &NoopSink,
        &capacity,
        Path::new(crate::recording::recording_worker::FFMPEG_BINARY),
    )
    .await?;

    tokio::time::timeout(Duration::from_secs(5), started_rx).await??;
    queue.pause_active(&transfer.uuid).await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while queue.workers_running().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let active = queue.active.read().await;
    assert_eq!(active[0].state, RecordingTaskState::Paused);
    assert!(active[0].paused);
    assert_eq!(stub.release_count(), 1);
    server.abort();
    Ok(())
}

#[tokio::test]
async fn active_vod_transfer_retries_transient_error_and_completes() -> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::AsyncWriteExt;

    let dir = tempfile::tempdir()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(async move {
        // Attempt 1: return HTTP 502 to trigger DownloadExecutionResult::Retryable.
        let (mut socket_1, _) = listener.accept().await?;
        let _ = super::read_request(&mut socket_1).await?;
        socket_1.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await?;
        drop(socket_1);
        // Attempt 2: serve complete VOD payload.
        let (mut socket_2, _) = listener.accept().await?;
        let _ = super::read_request(&mut socket_2).await?;
        socket_2.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789").await?;
        Ok::<_, std::io::Error>(())
    });

    let app_config = app_config_with_listener();
    let mut config = (*app_config.config.load_full()).clone();
    config.api.port = port;
    app_config.config.store(Arc::new(config));

    let queue = Arc::new(RecordingQueue::new_persistent(dir.path(), dir.path())?);
    let mut transfer = scheduled_task(RecordingKind::Vod, chrono::Utc::now().timestamp(), 300);
    transfer.uuid = "vod-retry".to_string();
    transfer.state = RecordingTaskState::Queued;
    transfer.input_name = Some(Arc::from("provider"));
    transfer.recording.source.virtual_id = "42".to_string();
    transfer.file_dir = dir.path().to_path_buf();
    transfer.file_path = dir.path().join("retry.mp4");
    let persisted = RecordingQueue::to_persisted(&transfer);
    crate::recording::recording_queue::mutate(&queue, move |candidate| {
        candidate.queue.push(persisted.clone());
        Ok(())
    })
    .await?;

    let rec_cfg = RecordingConfig::from(&shared::model::RecordingConfigDto {
        enabled: true,
        retry_max_attempts: 2,
        retry_backoff_initial_secs: 1,
        retry_backoff_max_secs: 1,
        retry_backoff_jitter_percent: 0,
        ..Default::default()
    });
    let stub = StubCapacity::with_room();
    let capacity: Arc<dyn RecordingCapacityPort> = stub.clone();
    ensure_recording_worker_running(
        &app_config,
        &test_http_clients(),
        &rec_cfg,
        &queue,
        &NoopSink,
        &capacity,
        Path::new(crate::recording::recording_worker::FFMPEG_BINARY),
    )
    .await?;

    let settled = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(done) = queue.finished.read().await.first().cloned() {
                break done;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    server.await??;

    assert_eq!(settled.state, RecordingTaskState::Completed, "{:?}", settled.error);
    assert_eq!(settled.retry_attempts, 1);
    assert_eq!(tokio::fs::read(&transfer.file_path).await?, b"0123456789");
    assert_eq!(stub.acquire_count(), 2);
    assert_eq!(stub.release_count(), 2);
    Ok(())
}
