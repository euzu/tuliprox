use shared::model::{JobDurationStatsDto, JobLaneMetricsDto, JobResourceSuccessDto};
use std::collections::{HashMap, VecDeque};

/// Samples kept per duration; the stats describe recent behaviour, not the whole uptime.
const DURATION_WINDOW: usize = 256;
/// Resources reported under `last_success`, newest first.
const LAST_SUCCESS_REPORTED: usize = 64;

#[derive(Debug, Default)]
pub(crate) struct DurationWindow {
    samples: VecDeque<u64>,
}

impl DurationWindow {
    pub(crate) fn record(&mut self, ms: u64) {
        if self.samples.len() == DURATION_WINDOW {
            self.samples.pop_front();
        }
        self.samples.push_back(ms);
    }

    pub(crate) fn mean(&self) -> Option<u64> {
        let count = u64::try_from(self.samples.len()).ok().filter(|count| *count > 0)?;
        Some(self.samples.iter().sum::<u64>() / count)
    }

    pub(crate) fn stats(&self) -> JobDurationStatsDto {
        if self.samples.is_empty() {
            return JobDurationStatsDto::default();
        }
        let mut sorted: Vec<u64> = self.samples.iter().copied().collect();
        sorted.sort_unstable();
        // Nearest-rank percentile: the smallest sample at or above 95 % of the set.
        let rank = (sorted.len() * 95).div_ceil(100).max(1);
        JobDurationStatsDto {
            samples: u32::try_from(sorted.len()).unwrap_or(u32::MAX),
            avg_ms: self.mean().unwrap_or_default(),
            p95_ms: sorted[rank - 1],
            max_ms: sorted.last().copied().unwrap_or_default(),
        }
    }
}

/// A lane's counters. Everything here is reported by [`LaneMetrics::to_dto`].
#[derive(Debug, Default)]
pub(crate) struct LaneMetrics {
    pub(crate) submitted: u64,
    pub(crate) accepted: u64,
    pub(crate) merged: u64,
    pub(crate) rejected_full: u64,
    pub(crate) rejected_source_limit: u64,
    pub(crate) started: u64,
    pub(crate) succeeded: u64,
    pub(crate) partial: u64,
    pub(crate) failed: u64,
    pub(crate) cancelled: u64,
    pub(crate) expired: u64,
    pub(crate) restored: u64,
    pub(crate) peak_queued: usize,
    pub(crate) peak_running: usize,
    pub(crate) wait: DurationWindow,
    pub(crate) run: DurationWindow,
    pub(crate) last_success: HashMap<String, i64>,
}

impl LaneMetrics {
    pub(crate) fn observe_depth(&mut self, queued: usize, running: usize) {
        self.peak_queued = self.peak_queued.max(queued);
        self.peak_running = self.peak_running.max(running);
    }

    #[allow(clippy::cast_precision_loss)]
    fn success_rate(&self) -> Option<f64> {
        let finished = self.succeeded + self.partial + self.failed;
        (finished > 0).then_some((self.succeeded as f64 + self.partial as f64 / 2.0) / finished as f64)
    }

    pub(crate) fn to_dto(&self, queued: usize, running: usize) -> JobLaneMetricsDto {
        let mut last_success: Vec<JobResourceSuccessDto> = self
            .last_success
            .iter()
            .map(|(resource, at)| JobResourceSuccessDto { resource: resource.clone(), at: *at })
            .collect();
        last_success.sort_by(|left, right| right.at.cmp(&left.at).then_with(|| left.resource.cmp(&right.resource)));
        last_success.truncate(LAST_SUCCESS_REPORTED);
        let count = |value: usize| u32::try_from(value).unwrap_or(u32::MAX);
        JobLaneMetricsDto {
            submitted: self.submitted,
            accepted: self.accepted,
            merged: self.merged,
            rejected_full: self.rejected_full,
            rejected_source_limit: self.rejected_source_limit,
            started: self.started,
            succeeded: self.succeeded,
            partial: self.partial,
            failed: self.failed,
            cancelled: self.cancelled,
            expired: self.expired,
            restored: self.restored,
            queued: count(queued),
            running: count(running),
            peak_queued: count(self.peak_queued),
            peak_running: count(self.peak_running),
            wait: self.wait.stats(),
            run: self.run.stats(),
            success_rate: self.success_rate(),
            last_success,
        }
    }
}
