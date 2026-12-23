use super::scheduled_task;
use crate::recording::recording_queue::{RecordingControl, RecordingQueue};
use shared::model::{RecordingKind, RecordingTaskState};
use tuliprox_core::model::RecordingConfig;

#[tokio::test]
async fn media_retry_waiting_and_limit_keep_the_transfer_cause() -> Result<(), Box<dyn std::error::Error>> {
    for kind in [RecordingKind::Vod, RecordingKind::Series] {
        let queue = RecordingQueue::new();
        let task = scheduled_task(kind, chrono::Utc::now().timestamp(), 300);
        let persisted = RecordingQueue::to_persisted(&task);
        crate::recording::recording_queue::mutate(&queue, move |candidate| {
            candidate.active = vec![persisted.clone()];
            Ok(())
        })
        .await?;
        let config = RecordingConfig::from(&shared::model::RecordingConfigDto {
            retry_max_attempts: 1,
            retry_backoff_initial_secs: 1,
            retry_backoff_max_secs: 1,
            retry_backoff_jitter_percent: 0,
            ..Default::default()
        });
        let cause = "Error while opening stream: (http://user:password@upstream.example/live/1?token=secret) Operation timed out";
        let public_cause = crate::recording::recording_worker::redact_url_tokens(cause);
        assert_eq!(public_cause, "Error while opening stream: [stream URL] Operation timed out");
        let retry = super::super::prepare_active_retry(&queue, "task", &config, &public_cause, false).await?;
        assert!(matches!(retry, Some(super::super::RetryCommit::Waiting { delay_secs: 1, attempts: 1 })));
        {
            let active = queue.active.read().await;
            let active = active.first().ok_or("active transfer missing")?;
            assert_eq!(active.state, RecordingTaskState::RetryWaiting);
            assert!(active.error.as_deref().is_some_and(|error| error.contains(&public_cause)));
            assert!(active.next_retry_at.is_some());
        }
        let retry = super::super::prepare_active_retry(&queue, "task", &config, &public_cause, false).await?;
        assert!(matches!(retry, Some(super::super::RetryCommit::Failed { .. })));
        let finished = queue.finished.read().await;
        let failed = finished.first().ok_or("terminal transfer missing")?;
        assert_eq!(failed.state, RecordingTaskState::Failed);
        assert_eq!(
            failed.error.as_deref(),
            Some(format!("Retry limit reached after 1 attempts: {public_cause}").as_str())
        );
        assert_eq!(failed.recording.reserved_bytes, 0);
        assert!(failed.next_retry_at.is_none());
    }
    Ok(())
}

/// The user cancels after the worker saw its error and before it commits the outcome.
#[tokio::test]
async fn a_cancel_before_the_commit_wins_over_a_failure_and_a_retry() -> Result<(), Box<dyn std::error::Error>> {
    for is_retry in [false, true] {
        let queue = RecordingQueue::new();
        let task = scheduled_task(RecordingKind::Vod, chrono::Utc::now().timestamp(), 300);
        let mut persisted = RecordingQueue::to_persisted(&task);
        persisted.state = RecordingTaskState::Running;
        crate::recording::recording_queue::mutate(&queue, move |candidate| {
            candidate.active = vec![persisted.clone()];
            Ok(())
        })
        .await?;
        let _worker = queue.claim_worker("task").await.ok_or("worker missing")?;
        assert_eq!(queue.cancel_requested("task").await?, Some(false));

        if is_retry {
            let config = RecordingConfig::from(&shared::model::RecordingConfigDto::default());
            assert!(super::super::prepare_active_retry(&queue, "task", &config, "timed out", false).await?.is_none());
        } else {
            assert!(!super::super::fail_active_download(&queue, "task", "timed out").await?);
        }
        assert_eq!(queue.active.read().await.first().map(|task| task.state), Some(RecordingTaskState::Cancelling));

        assert!(super::super::settle_pending_cancel(&queue, "task").await?);
        assert!(queue.active.read().await.is_empty());
        assert_eq!(*queue.worker("task").control_signal.read().await, RecordingControl::None);
        let finished = queue.finished.read().await;
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].state, RecordingTaskState::Cancelled);
        assert_eq!(finished[0].error.as_deref(), Some("Cancelled by user"));
        drop(finished);
        assert!(!super::super::settle_pending_cancel(&queue, "task").await?);
    }
    Ok(())
}

#[tokio::test]
async fn a_cancel_before_a_live_capture_starts_wins_and_later_the_failure_keeps_its_reason(
) -> Result<(), Box<dyn std::error::Error>> {
    for has_started in [false, true] {
        let queue = RecordingQueue::new();
        let task = scheduled_task(RecordingKind::Live, chrono::Utc::now().timestamp(), 300);
        let mut persisted = RecordingQueue::to_persisted(&task);
        persisted.state = RecordingTaskState::Running;
        persisted.recording.provider_started = has_started;
        crate::recording::recording_queue::mutate(&queue, move |candidate| {
            candidate.active = vec![persisted.clone()];
            Ok(())
        })
        .await?;
        let _worker = queue.claim_worker("task").await.ok_or("worker missing")?;
        assert_eq!(queue.cancel_requested("task").await?, Some(false));

        assert_eq!(super::super::fail_active_download(&queue, "task", "no data").await?, has_started);
        let failed = queue.finished.read().await.first().map(|task| (task.state, task.error.clone()));
        assert_eq!(failed, has_started.then(|| (RecordingTaskState::Failed, Some("no data".to_string()))));
    }
    Ok(())
}
