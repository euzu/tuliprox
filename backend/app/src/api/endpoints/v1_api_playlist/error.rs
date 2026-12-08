use axum::response::Response;
use shared::model::JOB_LANE_PLAYLIST_UPDATE;
use tuliprox_jobs::JobRejection;

/// Why a playlist update was not queued: the queue refused it - full, the
/// source's share used up, or the lane shutting down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::api) enum ManualUpdateEnqueueError {
    Rejected(JobRejection),
}

impl From<JobRejection> for ManualUpdateEnqueueError {
    fn from(rejection: JobRejection) -> Self { Self::Rejected(rejection) }
}

impl ManualUpdateEnqueueError {
    /// `409` for a full queue, `429` for a used-up source share, `503` while the
    /// lane shuts down - each with a `JobRejectedDto` body and, where there is a
    /// hint, `Retry-After`.
    pub(in crate::api) fn into_response(self) -> Response {
        let Self::Rejected(rejection) = self;
        crate::api::endpoints::jobs_api::job_rejection_response(JOB_LANE_PLAYLIST_UPDATE, &rejection)
    }
}
