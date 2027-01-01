use super::{ActiveProviderManager, ActiveProviderManagerCore};
use crate::EventManager;
use std::sync::Arc;
use tuliprox_core::model::AppConfig;
use tuliprox_repository::{ProviderAccountInfoStore, ProviderAccountObservationCommit};

/// Commits an account observation to `store`, emits any mismatch notification, and refreshes
/// running provider lineups when an effective connection limit changes.
#[allow(clippy::too_many_arguments)]
pub fn commit_and_apply_provider_account_info(
    store: &ProviderAccountInfoStore,
    app_config: &AppConfig,
    event_manager: &EventManager,
    active_provider: &ActiveProviderManagerCore,
    input_name: Option<&str>,
    account_name: &str,
    identity: shared::model::ProviderAccountIdentity,
    observation: ProviderAccountObservationCommit,
) {
    match store.commit_observation(&app_config.sources, input_name, account_name, identity, observation) {
        Ok(outcome) => {
            if let Some(event) = outcome.mismatch_event {
                event_manager.send_event(shared::model::EventMessage::ProviderAccountMismatch(event));
            }
            if outcome.effective_limit_changed {
                active_provider.update_config(app_config);
            }
        }
        Err(err) => {
            log::warn!(
                "Failed to persist provider account info for {}: {err}",
                shared::utils::sanitize_sensitive_info(account_name)
            );
        }
    }
}

impl ActiveProviderManagerCore {
    pub(crate) fn record_observed_provider_account(
        &self,
        observation: &tuliprox_core::model::ProviderAccountObservation,
        event_manager: &EventManager,
    ) {
        if let Some(hook) = self.account_info_hook.get() {
            hook(self, observation, event_manager);
        }
    }
}

impl ActiveProviderManager {
    pub fn observe_account(
        &self,
        observation: tuliprox_core::model::ProviderAccountObservation,
    ) -> Option<tuliprox_core::model::ProviderAccountObservation> {
        self.core.providers.observe_account(observation)
    }

    pub fn reset_account_health(&self, name: &Arc<str>) { self.core.providers.forget_account_health(name); }
    pub fn pending_account_observations(&self) -> Vec<tuliprox_core::model::ProviderAccountObservation> {
        self.core.providers.pending_account_observations()
    }
    pub fn is_observation_pending(&self, observation: &tuliprox_core::model::ProviderAccountObservation) -> bool {
        self.core.providers.is_observation_pending(observation)
    }
    pub fn acknowledge_account_observation(&self, observation: &tuliprox_core::model::ProviderAccountObservation) {
        self.core.providers.acknowledge_account_observation(observation);
    }
    pub fn request_account_probe(&self, name: &Arc<str>) { self.core.providers.request_account_probe(name); }
    pub fn is_account_probe_requested(&self, name: &Arc<str>) -> bool {
        self.core.providers.is_account_probe_requested(name)
    }
    pub fn clear_account_probe(&self, name: &Arc<str>) { self.core.providers.clear_account_probe(name); }
    pub async fn account_health_changed(&self) { self.core.providers.account_health_changed.notified().await; }
}
