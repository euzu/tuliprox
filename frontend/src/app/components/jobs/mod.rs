//! Views of the background job queue: the queue panel of a lane, the stats tiles of the
//! lanes, the Jobs overview page, and the words for a refused request.

mod job_format;
mod job_metrics_card;
mod job_queue_panel;
mod jobs_view;
mod use_job_refresh;

pub use self::{
    job_format::{job_lane_is_serial, job_lane_title, job_rejected_message},
    job_metrics_card::JobMetricsCards,
    job_queue_panel::JobQueuePanel,
    jobs_view::JobsView,
};

/// Whether the user may read at least one job lane, and so open the Jobs page.
pub fn can_read_any_job_lane(auth: &crate::services::AuthService) -> bool {
    shared::model::JOB_LANES.iter().any(|lane| auth.has_permission(shared::model::job_lane_read_permission(lane)))
}
