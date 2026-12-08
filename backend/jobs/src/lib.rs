//! A generic queue for long-running background jobs.
//!
//! A [`JobLane`] is one named queue with its own settings: how many jobs may
//! wait ([`LaneSettings::queue_size`]), how many may run at once
//! ([`LaneSettings::max_parallel`]), how long a job may wait, how many waiting
//! jobs one source may hold, how much history is kept and whether waiting jobs
//! survive a restart. The work itself is a [`JobExecutor`]: the lane decides
//! *when* a job runs, the executor decides *what* running it means.
//!
//! What a lane guarantees:
//!
//! * **Order.** Waiting jobs start by priority, then by arrival.
//!   [`JobLane::promote`] moves one to the front.
//! * **No conflicting work.** A job names the resources it touches
//!   ([`JobResources`]). Two jobs sharing one never run together, and a job
//!   that is waiting for a resource is never overtaken by a later job that
//!   needs the same resource, so a busy lane cannot starve it.
//! * **Bounded queue.** A full queue refuses the request
//!   ([`JobRejection`]) rather than blocking or silently dropping it. A request
//!   whose `dedupe_key` matches a waiting job is folded into that job instead.
//! * **Cancellation.** A waiting job is removed. A running job's
//!   [`JobContext::cancelled`] fires; the executor decides how to stop.
//! * **Visibility.** Every change is reported to a [`JobEventSink`], and
//!   [`LaneHandle`] answers snapshots, history and metrics in the
//!   `shared::model` wire types.
//!
//! [`JobRegistry`] holds every lane behind the type-erased [`LaneHandle`], so the
//! API layer lists, cancels and reorders jobs without knowing their payloads.

mod clock;
mod executor;
mod lane;
mod metrics;
mod registry;
mod request;
mod resources;
mod settings;
mod state;
mod store;

pub use executor::{JobContext, JobExecutor, JobOutcome, JobOutcomeState};
pub use lane::{JobFlush, JobLane, JobWait, LaneHandle};
pub use registry::JobRegistry;
pub use request::{JobAccepted, JobActionError, JobRejection, JobRequest, JobSubmitOutcome};
pub use resources::JobResources;
pub use settings::LaneSettings;
pub use store::{FileJobStore, JobStore, NoJobStore, PersistedJob};

/// Receives every change to every job of a lane.
///
/// Called with the lane's lock released, but synchronously: an implementation
/// must not block. The app forwards these to its event bus.
pub trait JobEventSink: Send + Sync + 'static {
    fn job_changed(&self, event: shared::model::JobEventDto);
}

/// A sink that drops every event.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoJobEvents;

impl JobEventSink for NoJobEvents {
    fn job_changed(&self, _event: shared::model::JobEventDto) {}
}

/// A process-unique, 128-bit job id in hex.
#[must_use]
pub fn generate_job_id() -> String { format!("{:016x}{:016x}", fastrand::u64(..), fastrand::u64(..)) }

#[cfg(test)]
mod tests;
