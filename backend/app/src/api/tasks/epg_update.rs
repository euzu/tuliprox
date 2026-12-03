//! Runs a standalone EPG refresh for the scheduler and the REST API, and announces its outcome.

use crate::{
    api::model::{share_plugins, AppState},
    processing::processor::{exec_epg_processing, EpgUpdateRun},
};
use shared::model::{EpgUpdateSummary, EventMessage, InputRefreshPolicy};
use std::sync::Arc;

/// What to refresh. Empty lists mean everything.
#[derive(Debug, Clone, Default)]
pub struct EpgUpdateScope {
    pub targets: Vec<String>,
    pub epg_sources: Vec<String>,
    pub policy: InputRefreshPolicy,
}

/// Runs one refresh (waiting for the `epg_refresh` permit) and publishes `EventMessage::EpgUpdate`.
pub async fn run_epg_update(
    client: &reqwest::Client,
    app_state: &Arc<AppState>,
    scope: EpgUpdateScope,
) -> EpgUpdateSummary {
    let summary = exec_epg_processing(EpgUpdateRun {
        client: client.clone(),
        app_config: Arc::clone(&app_state.app_config),
        events: Arc::clone(&app_state.event_manager),
        plugins: share_plugins(&app_state.plugins),
        update_guard: Some(app_state.playlist_updates.update_guard.clone()),
        targets: scope.targets,
        epg_sources: scope.epg_sources,
        policy: scope.policy,
        maintenance: Some(Arc::clone(&app_state.maintenance) as Arc<dyn crate::model::MaintenanceGate>),
        playlist_state: Some(Arc::clone(&app_state.playlists)),
    })
    .await;
    app_state.event_manager.send_event(EventMessage::EpgUpdate(summary.clone()));
    summary
}

/// Names in `requested` that are not configured, so a typo is reported instead of silently matching nothing.
pub fn unknown_epg_update_names(app_state: &AppState, scope: &EpgUpdateScope) -> Vec<String> {
    let sources = app_state.app_config.sources.load();
    let mut unknown: Vec<String> = scope
        .targets
        .iter()
        .filter(|name| sources.get_target_by_name(name).is_none())
        .map(|name| format!("target '{name}'"))
        .collect();
    let shared = sources.shared_epg_sources();
    unknown.extend(
        scope
            .epg_sources
            .iter()
            .filter(|name| !shared.iter().any(|source| source.name.as_ref() == name.as_str()))
            .map(|name| format!("epg_source '{name}'")),
    );
    unknown
}
