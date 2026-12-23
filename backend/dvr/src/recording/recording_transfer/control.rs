use super::{DownloadExecutionResult, DOWNLOAD_PREEMPTED_REASON, RECORDING_PREEMPTED_REASON};
use crate::recording::recording_queue::{RecordingControl, RecordingQueue, RecordingTask};
use shared::model::RecordingKind;
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::{Notify, RwLock},
    time::{Duration, Instant},
};

pub(super) fn current_download_control(control_signal: &RwLock<RecordingControl>) -> RecordingControl {
    control_signal.try_read().map_or(RecordingControl::None, |control| *control)
}

/// Waits for a pause, cancel or restart. One that was given before the wait counts as well: `notify_waiters` only
/// wakes who already waits, so the signal is read after the registration.
pub(super) async fn next_download_control(
    control_signal: &RwLock<RecordingControl>,
    control_notify: &Notify,
) -> RecordingControl {
    loop {
        let notified = control_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let control = *control_signal.read().await;
        if control != RecordingControl::None {
            return control;
        }
        notified.await;
    }
}

pub(super) fn should_exit_worker_after_preempt(control: RecordingControl) -> bool {
    control == RecordingControl::Restart
}

/// Close the writer for a pause, cancel or restart, so everything received
/// so far is on disk before the worker reports the outcome.
pub(super) async fn handle_download_control<W>(
    control: RecordingControl,
    buf_writer: &mut W,
) -> Option<DownloadExecutionResult>
where
    W: AsyncWrite + Unpin,
{
    let outcome = handle_download_control_without_writer(control)?;
    let closed = async {
        buf_writer.flush().await?;
        buf_writer.shutdown().await
    };
    if let Err(err) = closed.await {
        return Some(DownloadExecutionResult::Failed(err.to_string()));
    }
    Some(outcome)
}

pub(super) fn handle_download_control_without_writer(control: RecordingControl) -> Option<DownloadExecutionResult> {
    match control {
        RecordingControl::Pause => Some(DownloadExecutionResult::Paused),
        RecordingControl::Cancel => Some(DownloadExecutionResult::Cancelled),
        RecordingControl::Restart => Some(DownloadExecutionResult::Preempted),
        RecordingControl::None => None,
    }
}

pub(super) fn recording_deadline_instant(task: &RecordingTask) -> Option<Instant> {
    if task.kind != RecordingKind::Live {
        return None;
    }
    let (start_at, duration_secs) = task.scheduled_start().zip(task.scheduled_duration_secs())?;
    let deadline_ts = start_at.saturating_add(i64::try_from(duration_secs).unwrap_or(i64::MAX));
    let now_ts = chrono::Utc::now().timestamp();
    if now_ts >= deadline_ts {
        return Some(Instant::now());
    }
    let remaining_secs = u64::try_from(deadline_ts.saturating_sub(now_ts)).ok()?;
    Some(Instant::now() + Duration::from_secs(remaining_secs))
}

pub(super) async fn continue_after_pause(download_queue: &RecordingQueue, uuid: &str) -> bool {
    download_queue.active.read().await.iter().any(|task| task.uuid == uuid && !task.paused && !task.finished)
}

pub(super) fn preemption_reason_for(download: &RecordingTask) -> &'static str {
    match download.kind {
        RecordingKind::Vod | RecordingKind::Series => DOWNLOAD_PREEMPTED_REASON,
        RecordingKind::Live => RECORDING_PREEMPTED_REASON,
    }
}

#[cfg(test)]
mod tests {
    use super::next_download_control;
    use crate::recording::recording_queue::RecordingControl;
    use tokio::{
        sync::{Notify, RwLock},
        time::{timeout, Duration},
    };

    #[tokio::test(start_paused = true)]
    async fn a_cancel_before_the_wait_is_not_lost() {
        let (signal, notify) = (RwLock::new(RecordingControl::Cancel), Notify::new());
        notify.notify_waiters();
        let control = timeout(Duration::from_secs(60), next_download_control(&signal, &notify)).await;
        assert_eq!(control.ok(), Some(RecordingControl::Cancel));
    }

    #[tokio::test(start_paused = true)]
    async fn a_wakeup_without_an_order_keeps_waiting() {
        let (signal, notify) = (RwLock::new(RecordingControl::None), Notify::new());
        let orders = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            notify.notify_waiters();
            tokio::time::sleep(Duration::from_secs(1)).await;
            *signal.write().await = RecordingControl::Pause;
            notify.notify_waiters();
        };
        let (control, ()) = tokio::join!(next_download_control(&signal, &notify), orders);
        assert_eq!(control, RecordingControl::Pause);
    }
}
