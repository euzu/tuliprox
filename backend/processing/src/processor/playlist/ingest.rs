#![allow(clippy::wildcard_imports)]

use super::{
    fetch_outcome::{apply_playlist_fetch_outcome, report_force_updates, CacheStatusScope},
    *,
};
use crate::imdb::ImdbRatingRuntime;
use std::path::Path;

/// What acquiring an input left in the current run.
#[derive(Debug, Clone)]
pub enum InputRunOutcome {
    /// Persisted and usable without errors, quality rejections, or maintenance bypass; later sources
    /// load it from disk and post-update sampling may run.
    Ready,
    /// Usable persisted/partial data for target building, but acquisition had errors, quality
    /// rejections, or maintenance bypass; later sources may reuse it, but post-update sampling must not run.
    Degraded,
    /// Failed; later sources get this error (if any) instead of a new fetch.
    Failed(Option<TuliproxError>),
}

pub(crate) struct PlaylistDownloadResult {
    pub downloaded_playlist: Vec<PlaylistGroup>,
    pub download_err: Vec<TuliproxError>,
    pub quality_rejections: Vec<ClusterUpdateRejection>,
    pub force_updates: Vec<ClusterForceUpdate>,
    pub was_cached: bool,
    pub persisted: bool,
    pub partial: bool,
    pub input_telemetry: Option<PlaylistUpdateInputTelemetry>,
    pending_status: Option<PendingInputStatusUpdate>,
    provider_failure_evidence: ProviderFailureEvidence,
}

struct PendingInputStatusUpdate {
    storage_path: PathBuf,
    status: input_cache::InputStatus,
    previous_clusters: HashMap<String, input_cache::ClusterStatus>,
    cluster_status_source: ClusterStatusSource,
}

impl PendingInputStatusUpdate {
    fn new(
        storage_path: PathBuf,
        status: input_cache::InputStatus,
        cluster_status_source: ClusterStatusSource,
    ) -> Self {
        Self { storage_path, previous_clusters: status.clusters.clone(), status, cluster_status_source }
    }
}

#[derive(Clone, Copy)]
struct PersistedSnapshotContext {
    effective_policy: InputRefreshPolicy,
    request_policy: Option<InputRefreshPolicy>,
    technical_failure: bool,
    storage_failure: bool,
    provider_failure_evidence: ProviderFailureEvidence,
    provider_cluster_count: usize,
}

/// Staged groups resolved against the provider groups they overlay.
///
/// Both directions are kept in sync, so one staged group can never overlay two provider categories
/// and one provider category can never receive two staged groups.
struct StagedOverlayAssignment {
    staged_by_provider: Vec<Option<usize>>,
    provider_by_staged: Vec<Option<usize>>,
    has_stream_id_evidence: Vec<bool>,
}

/// One provider category a staged group shares streams with.
struct StreamOverlap {
    hits: usize,
    staged_idx: usize,
    provider_idx: usize,
}

/// Cluster-scoped category ids of a merged playlist.
///
/// Provider category ids are reserved up front because they are authoritative: an overlaid group
/// keeps them, and a staged group that introduces a new category must not take them over.
#[derive(Default)]
struct GroupCategoryIds {
    used: HashMap<XtreamCluster, HashSet<u32>>,
    next_free: HashMap<XtreamCluster, u32>,
}

#[derive(Clone, Copy)]
struct PlaylistUpdateExecutionRef<'a> {
    run_id: &'a PlaylistUpdateRunId,
    execution_order: PlaylistUpdateRunOrder,
}

// The same completion contract applies to a source job (including EPG errors)
// and an indirect staged download, which has no separate source job.
struct InputCompletionFacts {
    job_state: InputJobState,
    had_errors: bool,
    had_quality_rejections: bool,
}

/// An immutable EPG download artifact cached on disk until every handle drops it.
#[derive(Debug)]
pub struct EpgArtifact {
    path: PathBuf,
}

impl EpgArtifact {
    #[must_use]
    pub fn new(path: PathBuf) -> Self { Self { path } }

    #[must_use]
    pub fn path(&self) -> &Path { &self.path }
}

impl Drop for EpgArtifact {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_file(&self.path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                log::warn!("Could not remove expired EPG artifact {}: {err}", self.path.display());
            }
        }
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

/// What a run that only refreshes guides downloads: the named EPG sources, or every source with `None`.
///
/// A selected source is downloaded even while its cache is valid. The others keep their stored file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EpgRefresh {
    pub sources: Option<Vec<String>>,
}

impl EpgRefresh {
    /// Whether a source with this name in `epg_sources` is downloaded; `None` is a source without a name.
    #[must_use]
    pub fn selects(&self, name: Option<&str>) -> bool {
        self.sources
            .as_ref()
            .is_none_or(|selected| name.is_some_and(|name| selected.iter().any(|candidate| candidate == name)))
    }
}

/// The EPG downloads of one run, keyed like [`RecentEpgDownloads`]. A run always reuses its own.
pub type EpgDownloads = Arc<Mutex<HashMap<Arc<str>, Arc<EpgArtifact>>>>;

/// How long a download of another run may still answer a request for the same EPG.
///
/// Parallel runs that read one EPG start close together; a run that starts later
/// downloads its own copy so it never works from a stale file.
pub const EPG_DOWNLOAD_SHARE_WINDOW: std::time::Duration = std::time::Duration::from_secs(120);

/// The EPG downloads of every run of the process within [`EPG_DOWNLOAD_SHARE_WINDOW`],
/// so parallel runs reading one EPG URL download it once.
#[derive(Debug, Default)]
pub struct RecentEpgDownloads(HashMap<Arc<str>, (Arc<EpgArtifact>, std::time::Instant)>);

impl RecentEpgDownloads {
    /// The process-wide instance.
    #[must_use]
    pub fn shared() -> &'static Mutex<Self> {
        static SHARED: std::sync::OnceLock<Mutex<RecentEpgDownloads>> = std::sync::OnceLock::new();
        SHARED.get_or_init(Mutex::default)
    }

    /// The artifact of a download of `key` that is still within the window.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<Arc<EpgArtifact>> {
        self.0
            .get(key)
            .filter(|(_, at)| at.elapsed() < EPG_DOWNLOAD_SHARE_WINDOW)
            .map(|(artifact, _)| Arc::clone(artifact))
    }

    /// Records an artifact finished at `at` and returns evicted/expired handles to drop outside the lock.
    pub fn insert(
        &mut self,
        key: Arc<str>,
        artifact: Arc<EpgArtifact>,
        at: std::time::Instant,
    ) -> Vec<Arc<EpgArtifact>> {
        let mut evicted = Vec::new();
        self.0.retain(|k, (existing, t)| {
            if *k != key && t.elapsed() < EPG_DOWNLOAD_SHARE_WINDOW {
                true
            } else {
                evicted.push(Arc::clone(existing));
                false
            }
        });
        self.0.insert(key, (artifact, at));
        evicted
    }

    #[cfg(test)]
    pub(crate) fn entry_count(&self) -> usize { self.0.len() }
}

pub struct PlaylistProcessingContext<E: EventSink, M: MetadataUpdateSink = NoopMetadataSink, P: PluginHost = NoPlugins>
{
    pub client: reqwest::Client,
    pub http_clients: Option<Arc<HttpClients>>,
    pub run_id: PlaylistUpdateRunId,
    pub execution_order: PlaylistUpdateRunOrder,
    pub config: Arc<AppConfig>,
    pub user_targets: Arc<ProcessTargets>,
    pub events: E,
    pub playlist_state: Option<Arc<PlaylistStorageState>>,
    /// Reverse-proxy header suppression, carried from the composition root.
    ///
    /// Nothing in the pipeline reads this today. It became visible when
    /// `load_input_playlist` stopped taking the whole context, and it is left in
    /// place rather than deleted because the plumbing exists in the API layer
    /// and in `exec_processing`'s signature: a configured value that is accepted
    /// and ignored is a behaviour question, not a refactoring one.
    #[allow(dead_code)]
    pub disabled_headers: Option<ReverseProxyDisabledHeaderConfig>,

    // Coordination
    /// Inputs acquired in this run, with their outcome. A failed input is not fetched again by a later
    /// source of the same run: it would only ask the failing provider once more.
    pub processed_inputs: Arc<Mutex<HashMap<Arc<str>, InputRunOutcome>>>,
    /// Completion precedence for this context's `run_id`, keyed by stable input ID.
    /// Fresh for every `exec_processing`; clones for parallel sources share it.
    pub(super) input_completions: Arc<Mutex<HashMap<u16, PlaylistUpdateState>>>,
    /// Completed EPG downloads in this run keyed by a hash of source type, configured source URL,
    /// request method, request headers and ICS byte limit; the resolved request target is not part of the key.
    /// Downloads of other runs are shared through [`RecentEpgDownloads`].
    pub epg_downloads: EpgDownloads,

    // New field for STRM probes & background updates
    pub provider_manager: Option<Arc<ActiveProviderManager>>,
    pub metadata_manager: Option<Arc<M>>,
    pub pre_processed_inputs: Option<Arc<HashSet<Arc<str>>>>,
    /// Set when the run exists to refresh guides, see [`EpgRefresh`].
    pub epg_refresh: Option<Arc<EpgRefresh>>,
    pub stalker_refresh_mode: StalkerRefreshMode,
    /// Resumable Stalker work that must remain `Pending` at input level.
    pub partial_refresh: Arc<std::sync::atomic::AtomicBool>,
    /// Completed, nonfatal quality decisions that make only the overall run partial.
    pub had_quality_rejections: Arc<std::sync::atomic::AtomicBool>,
    pub(super) replace_target_contents: bool,
    pub(super) publication_deadline: Option<Arc<TargetReplacementDeadline>>,
    /// Optional request-local behavior for one manually selected input.
    pub input_refresh: Option<InputRefreshOverride>,
    pub(crate) library_update_mode: LibraryUpdateMode,
    /// Inputs in maintenance: their persisted state is reused, their provider is not contacted.
    pub maintenance: Option<Arc<dyn tuliprox_core::model::MaintenanceGate>>,
    /// Plugin hooks awaited by the pipeline; [`NoPlugins`] compiles them out.
    pub plugins: P,
    pub override_status: Option<Arc<tuliprox_repository::OverrideStatusStore>>,
    /// `IMDb` ratings of this run: one config and one table snapshot for every target.
    pub imdb: ImdbRatingRuntime,
}

impl<E: EventSink, M: MetadataUpdateSink, P: PluginHost> PlaylistProcessingContext<E, M, P> {
    /// Route for the account that serves `input`, read from one snapshot of this run's clients.
    pub fn route_for(
        &self,
        input: &ConfigInput,
    ) -> Result<Option<Arc<tuliprox_core::model::ProxyRoute>>, TuliproxError> {
        let Some(clients) = self.http_clients.as_ref() else {
            return Ok(None);
        };
        Ok(Some(Arc::new(clients.proxy_manager.snapshot().route_for_account(input, None)?)))
    }

    /// Client for the account that serves `input`.
    pub fn client_for_input(
        &self,
        input: &ConfigInput,
    ) -> Result<std::borrow::Cow<'_, reqwest::Client>, TuliproxError> {
        let route = self.route_for(input)?;
        Ok(tuliprox_core::model::client_for_route(route.as_deref(), &self.client))
    }
}

#[cfg(any(test, feature = "test-support"))]
impl PlaylistProcessingContext<shared::model::NoopSink> {
    /// Routes this context's requests through a proxy snapshot, as a real run does.
    #[must_use]
    pub fn with_http_clients(mut self, clients: Arc<tuliprox_core::model::HttpClients>) -> Self {
        self.http_clients = Some(clients);
        self
    }

    /// Builds an isolated acquisition context for cross-crate EPG tests using real configuration.
    pub fn for_epg_test(config: Arc<AppConfig>, client: reqwest::Client) -> Self {
        Self {
            client,
            http_clients: None,
            run_id: "epg-test".into(),
            execution_order: PlaylistUpdateRunOrder::from(1),
            config,
            user_targets: Arc::new(ProcessTargets {
                enabled: false,
                inputs: Vec::new(),
                targets: Vec::new(),
                target_names: Vec::new(),
            }),
            events: shared::model::NoopSink,
            playlist_state: None,
            disabled_headers: None,
            processed_inputs: Arc::default(),
            input_completions: Arc::default(),
            epg_downloads: Arc::default(),
            provider_manager: None,
            metadata_manager: None,
            pre_processed_inputs: None,
            epg_refresh: None,
            stalker_refresh_mode: StalkerRefreshMode::Complete,
            partial_refresh: Arc::default(),
            had_quality_rejections: Arc::default(),
            replace_target_contents: false,
            imdb: ImdbRatingRuntime::default(),
            publication_deadline: None,
            input_refresh: None,
            library_update_mode: LibraryUpdateMode::ExistingCatalog,
            maintenance: None,
            plugins: NoPlugins,
            override_status: None,
        }
    }
}

#[cfg(test)]
mod pipeline_transparency_tests;

mod acquisition;
mod jobs;
mod overlay;
mod status;
mod telemetry;
#[allow(unused_imports, reason = "Retains the existing module interface in production and test builds.")]
pub(crate) use acquisition::{
    apply_managed_channels, apply_playlist_loaded_hook, download_input, invalidate_input_cache_status,
    load_cached_input_playlist,
};
pub(super) use jobs::report_input_completion;
#[allow(unused_imports, reason = "Retains the existing module interface in production and test builds.")]
pub(crate) use jobs::{
    create_broadcast_callback, create_input_stat, download_input_epg, panicked_input_job, process_input_job,
    process_input_job_inner, process_source, process_sources, report_input_job_completion, InputDownloadResult,
    InputJobResult, InputJobState,
};
pub(crate) use overlay::{apply_staged_overlay_groups, should_apply_staged_overlay};
#[allow(unused_imports, reason = "Retains the existing module interface in production and test builds.")]
pub(crate) use status::{
    cluster_selected, collect_effective_skip_clusters, filter_skipped_clusters_from_source, is_input_enabled,
    with_sequential_group,
};
use status::{ClusterStatusSource, ProviderFailureEvidence};
pub(crate) use telemetry::neutralize_overlaid_cluster_facts;
pub(super) use telemetry::{cluster_is_configured, PIPELINE_TRANSPARENCY_CLUSTERS};
#[cfg(test)]
use telemetry::{confirm_published_cluster_counts, persisted_cluster_snapshot};

#[cfg(any(test, feature = "test-support"))]
mod publication_fixture;
#[cfg(any(test, feature = "test-support"))]
pub use publication_fixture::{cache_fixture_status, publication_fixture_status};
