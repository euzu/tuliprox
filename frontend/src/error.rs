use serde::{Deserialize, Serialize};
use shared::model::JobRejectedDto;
use std::collections::HashMap;
use thiserror::Error as ThisError;

/// Conduit api error info for Unprocessable Entity error
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ErrorSetInfo {
    pub errors: HashMap<String, Vec<String>>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ErrorInfo {
    pub error: String,
}

/// Define all possible errors
#[derive(ThisError, Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// 400
    #[error("{0}")]
    BadRequest(String),

    /// 401
    #[error("Unauthorized")]
    Unauthorized,

    /// 403
    #[error("{0}")]
    Forbidden(String),

    /// 404
    #[error("Not Found")]
    NotFound,

    /// 409
    #[error("{0}")]
    Conflict(String),

    /// 409 or 429 from a job queue lane that refused the request: the queue is
    /// full, the caller's source already has its share of it, or it is closing.
    #[error("{}", .0.error)]
    JobRejected(JobRejectedDto),

    /// 412
    #[error("{0}")]
    PreconditionFailed(String),

    /// 428
    #[error("{0}")]
    PreconditionRequired(String),

    /// 422
    #[error("Unprocessable Entity: {0:?}")]
    UnprocessableEntity(ErrorSetInfo),

    /// 500
    #[error("{0}")]
    InternalServerError(String),

    /// Non-success HTTP response not covered by a dedicated variant.
    #[error("{0}")]
    HttpResponse(String),

    /// serde deserialize error
    #[error("Deserialize Error")]
    DeserializeError,

    /// request error
    #[error("Http Request Error")]
    RequestError,
}
