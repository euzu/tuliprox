//! Typed client of the background job queue routes (`/api/v1/jobs`).
//!
//! Reads need the lane's read permission, cancel, promote, retry, pausing and clearing the
//! history its write permission; see `shared::model::job_lane_read_permission`. Errors keep the
//! usual mapping: `Error::NotFound` for an unknown job, `Error::Conflict` for a
//! job that already finished (cancel) or no longer waits (promote).

use crate::{
    error::Error,
    services::{get_base_href, request_delete, request_get, request_post, Encoding},
    utils::encoding_for_query,
};
use serde::de::DeserializeOwned;
use shared::{
    model::{JobDto, JobLaneDto, JobsMetricsDto, JobsSnapshotDto},
    utils::concat_path_leading_slash,
};

#[derive(Default)]
pub struct JobService;

impl JobService {
    fn collection_url_from_base(base_href: &str) -> String {
        concat_path_leading_slash(base_href.trim_end_matches('/'), "api/v1/jobs")
    }

    /// The jobs collection followed by the given path segments, each URL-encoded.
    fn url(segments: &[&str]) -> String {
        segments.iter().fold(Self::collection_url_from_base(&get_base_href()), |url, segment| {
            concat_path_leading_slash(&url, &encoding_for_query(segment))
        })
    }

    async fn get<T>(url: &str) -> Result<T, Error>
    where
        T: DeserializeOwned + 'static + std::fmt::Debug,
    {
        request_get::<T>(url, None, Some(Encoding::Json)).await?.ok_or(Error::NotFound)
    }

    /// Every lane the caller may read.
    pub async fn fetch_snapshot() -> Result<JobsSnapshotDto, Error> { Self::get(&Self::url(&[])).await }

    /// Just the metrics of every lane the caller may read.
    pub async fn fetch_metrics() -> Result<JobsMetricsDto, Error> { Self::get(&Self::url(&["metrics"])).await }

    /// One lane: queue in start order, running jobs, history newest first, metrics and settings.
    pub async fn fetch_lane(lane: &str) -> Result<JobLaneDto, Error> { Self::get(&Self::url(&[lane])).await }

    pub async fn fetch_job(lane: &str, id: &str) -> Result<JobDto, Error> { Self::get(&Self::url(&[lane, id])).await }

    /// Cancels a job. A waiting job comes back `cancelled`; a running one comes back
    /// `running` with `cancel_requested` set and finishes `cancelled` later.
    pub async fn cancel(lane: &str, id: &str) -> Result<JobDto, Error> {
        request_delete::<JobDto>(&Self::url(&[lane, id]), None, Some(Encoding::Json)).await?.ok_or(Error::NotFound)
    }

    /// Moves a waiting job to the front of its lane.
    pub async fn promote(lane: &str, id: &str) -> Result<JobDto, Error> {
        request_post::<_, JobDto>(&Self::url(&[lane, id, "promote"]), (), None, Some(Encoding::Json))
            .await?
            .ok_or(Error::NotFound)
    }

    /// Queues a finished job again as a new job; `true` when it joined a job already waiting
    /// instead. `Error::Conflict` when it cannot be queued (it did not fail, or the server
    /// restarted since), `Error::JobRejected` when the queue refuses it.
    pub async fn retry(lane: &str, id: &str) -> Result<bool, Error> {
        request_post::<_, serde_json::Value>(&Self::url(&[lane, id, "retry"]), (), None, Some(Encoding::Json))
            .await?
            .map(|accepted| accepted.get("merged").and_then(serde_json::Value::as_bool).unwrap_or(false))
            .ok_or(Error::NotFound)
    }

    /// Pauses a lane, or starts its waiting jobs again.
    pub async fn set_paused(lane: &str, paused: bool) -> Result<(), Error> {
        let action = if paused { "pause" } else { "resume" };
        request_post::<_, serde_json::Value>(&Self::url(&[lane, action]), (), None, Some(Encoding::Json))
            .await?
            .map(drop)
            .ok_or(Error::NotFound)
    }

    /// Forgets the finished jobs of a lane.
    pub async fn clear_history(lane: &str) -> Result<(), Error> {
        request_delete::<serde_json::Value>(&Self::url(&[lane, "history"]), None, Some(Encoding::Json))
            .await?
            .map(|_| ())
            .ok_or(Error::NotFound)
    }
}

#[cfg(test)]
mod tests {
    use super::JobService;

    #[test]
    fn collection_url_never_becomes_protocol_relative() {
        assert_eq!(JobService::collection_url_from_base("/"), "/api/v1/jobs");
        assert_eq!(JobService::collection_url_from_base("/tuliprox/"), "/tuliprox/api/v1/jobs");
    }
}
