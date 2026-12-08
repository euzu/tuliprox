use crate::LaneHandle;
use shared::model::{JobLaneMetricsEntryDto, JobsMetricsDto, JobsSnapshotDto};
use std::sync::{Arc, RwLock};

/// Every lane of the process, by name, behind [`LaneHandle`].
#[derive(Default, Clone)]
pub struct JobRegistry {
    lanes: Arc<RwLock<Vec<Arc<dyn LaneHandle>>>>,
}

impl JobRegistry {
    #[must_use]
    pub fn new() -> Self { Self::default() }

    /// Adds a lane, replacing one of the same name.
    pub fn register(&self, lane: Arc<dyn LaneHandle>) {
        let mut lanes = self.lanes.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        lanes.retain(|existing| existing.name() != lane.name());
        lanes.push(lane);
    }

    #[must_use]
    pub fn lane(&self, name: &str) -> Option<Arc<dyn LaneHandle>> {
        self.lanes().into_iter().find(|lane| lane.name() == name)
    }

    #[must_use]
    pub fn lanes(&self) -> Vec<Arc<dyn LaneHandle>> {
        self.lanes.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// Every lane `visible` admits.
    pub fn snapshot(&self, visible: impl Fn(&str) -> bool) -> JobsSnapshotDto {
        JobsSnapshotDto {
            lanes: self.lanes().iter().filter(|lane| visible(lane.name())).map(|lane| lane.snapshot()).collect(),
        }
    }

    /// The metrics of every lane `visible` admits.
    pub fn metrics(&self, visible: impl Fn(&str) -> bool) -> JobsMetricsDto {
        JobsMetricsDto {
            lanes: self
                .lanes()
                .iter()
                .filter(|lane| visible(lane.name()))
                .map(|lane| JobLaneMetricsEntryDto { lane: lane.name().to_string(), metrics: lane.metrics() })
                .collect(),
        }
    }

    pub async fn shutdown(&self) {
        let lanes = self.lanes();
        for lane in &lanes {
            lane.shutdown();
        }
        for lane in &lanes {
            lane.flush().await;
        }
    }

    /// Starts dispatching on every registered lane that was created paused.
    pub fn resume(&self) {
        for lane in &self.lanes() {
            lane.resume();
        }
    }
}
