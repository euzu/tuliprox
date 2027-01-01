use crate::{
    api::model::{
        ActiveProviderManager, ActiveUserManager, ConnectionManager, EpgScanCoordinator, EventManager,
        PlaylistStorageState, SeriesLoadCoordinator, SharedStreamManager, StalkerResolveCoordinator,
    },
    model::{
        AppConfig, GracePeriodOptions, HdHomeRunDeviceConfig, HttpClients, MaintenanceRegistry, MaintenanceWrite,
        ReverseProxyDisabledHeaderConfig,
    },
    repository::GeoIp,
    utils::LRUResourceCache,
};
use arc_swap::{ArcSwap, ArcSwapOption};
use shared::model::EventMessage;
use std::sync::{atomic::AtomicI8, Arc};
use tokio::sync::RwLock;
use tuliprox_metadata::manager::MetadataUpdateManager;

mod auth_state;
mod cancel_tokens;
mod change_detection;
mod hidden_overlay;
mod hls_state;
mod http_clients;
pub mod music;
mod network_access;
mod override_state;
mod player_rpc_windows;
mod player_segments;
mod player_sessions;
mod playlist_update_control;
#[cfg(feature = "plugins")]
mod plugin_guide;
mod plugin_jobs;
mod plugin_state;
mod recording_state;
mod reload;
mod resource_cache;
mod system_jobs;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
mod transcode_gate;
mod tv;
mod update_runtime;
mod view;

#[cfg(all(test, feature = "plugins"))]
pub use self::test_support::create_test_plugin_system;
#[cfg(test)]
pub use self::test_support::{
    counting_runtime, create_test_app_state, create_test_app_state_with_manual_update_sender,
    create_test_app_state_with_playlist_lane, create_test_app_state_with_playlist_updates,
    create_test_app_state_with_plugins, create_test_app_state_with_system_jobs,
    create_test_app_state_with_unbound_system_jobs, create_test_maintenance, lock_sanitize_flag, sample_job_alert,
    sample_job_changed_event, sample_job_changed_event_job, test_storage_dir,
};
pub use self::{
    auth_state::*, cancel_tokens::*, hidden_overlay::*, hls_state::*, http_clients::*, music::*, override_state::*,
    player_rpc_windows::*, player_segments::*, player_sessions::*, playlist_update_control::*, plugin_state::*,
    recording_state::*, reload::*, resource_cache::*, system_jobs::*, transcode_gate::*, tv::*,
    update_runtime::stop_update_threads, view::*,
};
#[cfg(feature = "plugins")]
pub use self::{plugin_guide::AppPluginGuide, plugin_jobs::AppPluginJobs};

/// Root server state. It always lives behind one `Arc<AppState>` and is never
/// cloned, so a container that no subsystem shares on its own is held by
/// value; only handles that are passed out individually carry an `Arc`.
pub struct AppState {
    pub app_config: Arc<AppConfig>,
    pub http_clients: Arc<HttpClients>,
    pub cache: Arc<ArcSwapOption<RwLock<LRUResourceCache>>>,
    pub shared_stream_manager: Arc<SharedStreamManager>,
    pub hls: HlsState,
    pub recording: RecordingState,
    pub(crate) stalker_resolve_coordinator: StalkerResolveCoordinator,
    /// Coalesces concurrent series detail loads and caches recent failures per target and series.
    pub(crate) series_loads: Arc<SeriesLoadCoordinator>,
    /// Limits and caches the full scans of the per-target EPG databases (EPG inspection).
    pub(crate) epg_scans: EpgScanCoordinator,
    pub active_users: Arc<ActiveUserManager>,
    pub active_provider: Arc<ActiveProviderManager>,
    pub connection_manager: Arc<ConnectionManager>,
    pub event_manager: Arc<EventManager>,
    pub cancel_tokens: ArcSwap<CancelTokens>,
    pub playlists: Arc<PlaylistStorageState>,
    pub geoip: Arc<ArcSwapOption<GeoIp>>,
    pub metadata_manager: Arc<MetadataUpdateManager>,
    /// The published music index for the Subsonic API, empty while disabled.
    pub music_index: Arc<tuliprox_library::library::MusicIndexHolder>,
    /// Serializes every music override mutation of this server.
    pub music_override_lock: Arc<tokio::sync::Mutex<()>>,
    /// Stamp resets owed per metadata storage path after a failed
    /// save: a returning track whose reset could not be saved keeps
    /// its obligation here, scoped to the captured storage path,
    /// until a retry clears it. The obligation is also persisted in
    /// the override store, so a restart re-derives it and the next
    /// prune honors it instead of counting the absence from the old
    /// stamp.
    pub music_pending_stamp_resets:
        Arc<std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, std::collections::HashSet<String>>>>,
    /// Per-target music catalogs written by target runs, read lazily.
    pub music_target_catalogs: Arc<MusicTargetCatalogs>,
    /// Cached per-target music views derived from catalog and index.
    pub music_views: Arc<MusicViewCache>,
    /// Running Subsonic transcodes, capped by the live config value.
    pub subsonic_transcodes: Arc<TranscodeGate>,
    /// Open web players, capped by the live config value.
    pub player_sessions: Arc<PlayerSessions>,
    /// Radio stations and their supervised pipelines.
    pub radio: Arc<RadioRegistry>,
    /// TV channels and their supervised HLS pipelines.
    pub tv: Arc<TvRegistry>,
    /// Per-user Subsonic state: stars, ratings, plays, playlists, queue, bookmarks.
    pub subsonic_users: Arc<SubsonicUserState>,
    /// Persistent provider-reported account limits, status, and mismatch state.
    pub provider_account_info: Arc<tuliprox_repository::ProviderAccountInfoStore>,
    pub auth: AuthState,
    pub playlist_updates: PlaylistUpdateControl,
    /// Every background job lane, for the jobs API.
    pub jobs: tuliprox_jobs::JobRegistry,
    /// The library scan, `GeoIp` and `IMDb` lanes.
    pub system_jobs: SystemJobs,
    /// Manual override files and the applied-revision store, shared by every request.
    pub overrides: OverrideState,
    /// Inputs taken out of service; read on every new stream request.
    pub maintenance: Arc<MaintenanceRegistry>,
    pub member_health: Arc<tuliprox_session::MemberHealthIndex>,
    pub failover_switch_registry: Arc<crate::api::api_utils::failover_group_runtime::FailoverSwitchRegistry>,
    /// Plugin hooks handed to every playlist update this server runs.
    pub plugins: AppPlugins,
    /// Runs the final shutdown sequence once: the signal task and
    /// the main task share this cell, so the second caller awaits
    /// the first run instead of running the sequence again.
    pub(crate) shutdown_once: tokio::sync::OnceCell<()>,
    /// Configuration epoch of the list fingerprints, shared by every request.
    pub(crate) list_etag: crate::api::endpoints::list_etag::ListEtagState,
}

impl AppState {
    /// Pair an ID-based UI request with the same loaded source snapshot used to resolve it.
    pub(crate) fn playlist_sources_for_request(
        &self,
        headers: &axum::http::HeaderMap,
    ) -> Result<Arc<crate::model::SourcesConfig>, axum::http::StatusCode> {
        let sources = self.app_config.sources.load_full();
        if headers
            .get(axum::http::header::IF_MATCH)
            .is_some_and(|revision| revision.to_str().ok() != Some(sources.playlist_update_scope().revision().as_str()))
        {
            return Err(axum::http::StatusCode::PRECONDITION_FAILED);
        }
        Ok(sources)
    }

    /// One snapshot of the proxy assignments and the clients they select.
    pub fn proxy_snapshot(&self) -> std::sync::Arc<crate::model::ProxySnapshot> {
        self.http_clients.proxy_manager.snapshot()
    }

    /// Route for one account of `input`; `account_name` is the root or an alias. An input or
    /// account that is not part of the snapshot is refused instead of routed by default.
    pub fn route_for_account(
        &self,
        input: &crate::model::ConfigInput,
        account_name: Option<&str>,
    ) -> Result<crate::model::ProxyRoute, shared::error::TuliproxError> {
        self.proxy_snapshot().route_for_account(input, account_name)
    }

    /// Route for the account that serves `input` with a request URL that may select a provider.
    pub fn route_for_account_url(
        &self,
        input: &crate::model::ConfigInput,
        account_name: Option<&str>,
        request_url: &str,
    ) -> Result<crate::model::ProxyRoute, shared::error::TuliproxError> {
        self.proxy_snapshot().route_for_account_url(input, account_name, request_url)
    }

    /// Route for the account that serves `input` with a request URL that may select a provider.
    pub fn route_for_url(
        &self,
        input: &crate::model::ConfigInput,
        request_url: &str,
    ) -> Result<crate::model::ProxyRoute, shared::error::TuliproxError> {
        self.proxy_snapshot().route_for_url(input, request_url)
    }

    /// The configured input, unless it is in maintenance: for code that would contact its provider.
    pub fn contactable_input(&self, input_name: &Arc<str>) -> Option<Arc<crate::model::ConfigInput>> {
        self.app_config.get_input_by_name(input_name).filter(|input| !self.maintenance.is_in_maintenance(&input.name))
    }

    pub fn is_known_input_name(&self, input_name: &str) -> bool {
        self.app_config.sources.load().inputs.iter().any(|input| input.name.as_ref() == input_name)
    }

    pub fn known_input_names(&self) -> Vec<Arc<str>> {
        self.app_config.sources.load().inputs.iter().map(|input| Arc::clone(&input.name)).collect()
    }

    /// Emits the change event for a write that changed something.
    pub fn publish_maintenance(&self, write: MaintenanceWrite) -> std::io::Result<()> {
        if let Some(entries) = write? {
            self.event_manager.send_event(EventMessage::MaintenanceChanged(entries));
        }
        Ok(())
    }

    pub fn get_disabled_headers(&self) -> Option<ReverseProxyDisabledHeaderConfig> {
        self.app_config.get_disabled_headers()
    }

    pub fn get_grace_options(&self) -> GracePeriodOptions { self.app_config.get_grace_options() }

    pub fn should_use_manual_redirects(&self) -> bool { crate::model::should_use_manual_redirects(&self.app_config) }

    pub fn get_encrypt_secret(&self) -> [u8; 16] { self.app_config.get_encrypt_secret() }

    pub fn record_provider_account_observation(
        &self,
        input_name: Option<&str>,
        account_name: &str,
        identity: shared::model::ProviderAccountIdentity,
        observation: tuliprox_repository::ProviderAccountObservationCommit,
    ) {
        tuliprox_session::commit_and_apply_provider_account_info(
            &self.provider_account_info,
            &self.app_config,
            &self.event_manager,
            &self.active_provider,
            input_name,
            account_name,
            identity,
            observation,
        );
    }
}

#[derive(Clone)]
pub struct HdHomerunAppState {
    pub app_state: Arc<AppState>,
    pub device: Arc<HdHomeRunDeviceConfig>,
    pub hd_scan_state: Arc<AtomicI8>,
}

pub struct AppQosAggregationListener {
    pub member_health: Arc<tuliprox_session::MemberHealthIndex>,
}

impl tuliprox_session::qos_aggregation_manager::QosAggregationListener for AppQosAggregationListener {
    fn on_snapshots(&self, snapshots: &[tuliprox_repository::QosSnapshotRecord]) {
        let entries = snapshots.iter().map(|record| {
            let key = if record.provider_id > 0 {
                tuliprox_session::QosKey::Provider {
                    input: Arc::clone(&record.input_name),
                    provider_id: record.provider_id,
                }
            } else {
                tuliprox_session::QosKey::TargetMember {
                    target: Arc::clone(&record.target_name),
                    member_vid: record.virtual_id,
                }
            };
            let part = tuliprox_session::QosPart {
                score_24h: record.window_24h.score,
                score_7d: record.window_7d.score,
                confidence: record.window_24h.confidence,
                failure_streak: record.window_24h.successive_failure_streak,
            };
            (key, part)
        });
        self.member_health.replace_qos(entries);
    }
}
