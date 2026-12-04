use axum::{
    http::{header::RETRY_AFTER, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use shared::model::{JobRejectReason, JOB_LANE_PLAYLIST_UPDATE};
use tuliprox_jobs::JobRejection;

/// Why a playlist update was not queued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::api) enum ManualUpdateEnqueueError {
    /// The queue refused it: full, or this source already has its share waiting.
    Rejected(JobRejection),
    /// The queue is shutting down.
    Unavailable,
}

impl From<JobRejection> for ManualUpdateEnqueueError {
    fn from(rejection: JobRejection) -> Self {
        if rejection.reason == JobRejectReason::Closed {
            Self::Unavailable
        } else {
            Self::Rejected(rejection)
        }
    }
}

impl ManualUpdateEnqueueError {
    /// `409` for a full queue, `429` for a used-up source share, `503` while shutting down.
    ///
    /// The body is a `JobRejectedDto`; its `error` field keeps older clients,
    /// which only read that, working. `Retry-After` carries the retry hint.
    pub(in crate::api) fn into_response(self) -> Response {
        match self {
            Self::Rejected(rejection) => {
                let status = match rejection.reason {
                    JobRejectReason::SourceLimit => StatusCode::TOO_MANY_REQUESTS,
                    JobRejectReason::QueueFull | JobRejectReason::Closed => StatusCode::CONFLICT,
                };
                let dto = rejection.to_dto(JOB_LANE_PLAYLIST_UPDATE);
                let mut response = (status, Json(&dto)).into_response();
                if let Some(secs) = dto.retry_after_secs {
                    if let Ok(value) = HeaderValue::from_str(&secs.to_string()) {
                        response.headers_mut().insert(RETRY_AFTER, value);
                    }
                }
                response
            }
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }
}
