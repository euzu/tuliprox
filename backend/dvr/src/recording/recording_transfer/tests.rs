use super::{
    acquire_result_after_wait, acquire_result_for_control, commit_acquired_download, continue_after_pause,
    download_file, ensure_recording_worker_running, finalize_http_transfer, finish_active_and_promote,
    http_transfer_path, recording_deadline_instant, refresh_recording_progress,
    requeue_active_download_for_capacity_wait, reserve_recording_slot, start_recording_scheduler,
    wait_for_provider_slot, DownloadExecutionResult, ProviderAcquireResult, QuotaGate, RecordingNotificationPlan,
    SlotAttempt, DISK_GONE_BEFORE_START, DOWNLOAD_PREEMPTED_REASON, LIVE_CAPACITY_WINDOW_CLOSED, MAINTENANCE_REASON,
    QUOTA_EXCEEDED_DURING_TRANSFER,
};

mod admission;
mod behavior;
mod configuration;
mod lifecycle;
mod persistence;
mod protocol;
mod retry;
mod startup;
mod support;

#[cfg(unix)]
use self::support::ConcurrentLiveFixture;

/// Outbound clients for a test context; every route connects directly.
fn test_http_clients() -> std::sync::Arc<tuliprox_core::model::HttpClients> {
    std::sync::Arc::new(tuliprox_core::model::HttpClients::unconfigured().expect("unconfigured http clients"))
}
use self::support::{
    app_config_with_listener, bare_app_config, counting_ffmpeg, read_request, scheduled_task, serve_range_fixture,
    slot_queue, spawn_count, vod_entry,
};
