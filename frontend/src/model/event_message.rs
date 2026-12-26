use crate::model::BusyStatus;
use shared::model::{
    ActiveUserConnectionChange, ConfigType, JobEventDto, LibraryScanProgressEvent, PlaylistUpdateProgressEvent,
    PlaylistUpdateRunStateEvent, PluginImportProgressEvent, RecordingTaskDto, StatusCheck, StreamMeterEntry,
    SystemInfo, UserExpiryEvent,
};
use std::{rc::Rc, sync::Arc};

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum EventMessage {
    Unauthorized,
    ServerError(String),
    ServerStatus(Rc<StatusCheck>),
    ActiveUser(ActiveUserConnectionChange),
    ActiveProvider(Arc<str>, usize), // single provider
    ActiveProviderCount(usize),      // all provider
    ConfigChange(ConfigType),
    Busy(BusyStatus),
    PlaylistUpdate(PlaylistUpdateRunStateEvent),
    PlaylistUpdateProgress(PlaylistUpdateProgressEvent),
    WebSocketStatus(bool),
    SystemInfoUpdate(SystemInfo),
    LibraryScanProgress(LibraryScanProgressEvent),
    StreamMeterBatch(Rc<[StreamMeterEntry]>),
    RecordingSnapshot {
        revision: u64,
        available: bool,
        quota: shared::model::RecordingQuotaSummaryDto,
        tasks: Rc<Vec<RecordingTaskDto>>,
    },
    RecordingRulesChanged,
    /// The user plans were saved on this page.
    PlansChanged,
    MaintenanceChanged(Rc<shared::model::MaintenanceEntries>),
    /// Failover override sections of these targets changed on the server.
    FailoverOverridesChanged(Rc<Vec<String>>),
    /// The socket refused to serve recordings for an actionable reason.
    /// Carries the same stable code the REST routes use, so views map
    /// both through one i18n table.
    RecordingUnavailable {
        code: String,
    },
    PluginImportProgress(PluginImportProgressEvent),
    /// A background job was queued, merged, promoted, started, reported progress,
    /// was asked to stop, or finished.
    JobChanged(Arc<JobEventDto>),
    /// The metadata queue counts changed on the server. Views re-read
    /// the list and statistics over HTTP.
    MetadataQueueChanged,
    /// An API-proxy user is approaching or past their expiry date.
    UserExpiry(UserExpiryEvent),
}
