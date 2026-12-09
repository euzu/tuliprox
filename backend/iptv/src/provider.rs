//! One shape for "fetch this input's playlist", whatever kind of provider it is.
//!
//! The three provider families in this crate were modelled three different ways — M3U as
//! free functions, Xtream as free functions with a different arity, Stalker as a struct
//! client whose orchestration lives in `tuliprox-processing` — and each returned a
//! differently-shaped tuple. The dispatcher paid for that: a ninety-line `match` whose
//! arms each hand-assembled a six-element tuple, padding the fields their provider did not
//! produce with literal zeros and `false`s, and then destructured the lot positionally.
//! Two of those six elements were dead on arrival.
//!
//! [`PlaylistFetch`] is that result with names, and [`PlaylistProvider`] is the one method
//! every family can implement. Providers are constructed per-input with whatever they
//! individually need — an event sink, a refresh mode — so `fetch` takes only what all of
//! them take.
//!
//! Dispatch stays a `match` and stays statically dispatched: the win is that each arm now
//! names one type instead of assembling a tuple by position.

use crate::error::ProviderErrorKind;
use shared::{
    error::TuliproxError,
    model::{PlaylistGroup, UpdateQualityPolicy, XtreamCluster},
};
use std::{borrow::Cow, future::Future, sync::Arc};
use tuliprox_core::model::{
    AppConfig, ClusterForceUpdate, ClusterUpdateAcceptance, ClusterUpdateRejection, Config, ConfigInput, HttpClients,
    ProxySelection,
};

/// What a provider produced for one input.
///
/// `errors` is not exclusive with `groups`: a provider that fetched two of three clusters
/// reports both, and the dispatcher decides what that means for the input's cache status.
#[derive(Debug, Default)]
pub struct PlaylistFetch {
    pub groups: Vec<PlaylistGroup>,
    pub errors: Vec<TuliproxError>,
    /// Clusters explicitly identified at a failing acquisition/publication boundary.
    /// Unscoped errors must not be assigned to clusters by consumers.
    pub failed_clusters: Vec<XtreamCluster>,
    /// Explicitly completed cluster acquisitions/publications; independent of Quality.
    pub completed_clusters: Vec<XtreamCluster>,
    /// Completed normal Quality evaluations whose candidates were accepted.
    pub quality_acceptances: Vec<ClusterUpdateAcceptance>,
    /// Completed cluster updates that were rejected by the domain policy.
    /// These are nonfatal and are intentionally separate from `errors`.
    pub quality_rejections: Vec<ClusterUpdateRejection>,
    /// Clusters accepted through an explicit request-local quality bypass.
    pub force_updates: Vec<ClusterForceUpdate>,
    /// The provider wrote the playlist to disk itself, so the caller must not.
    pub persisted: bool,
    /// The fetch stopped part-way and should be resumed rather than treated as a result.
    /// Only the resumable Stalker refresh sets this.
    pub partial: bool,
}

impl PlaylistFetch {
    /// Keep the existing error and its known cluster together, without duplicate identities.
    pub fn record_cluster_error(&mut self, cluster: XtreamCluster, error: TuliproxError) {
        self.errors.push(error);
        if !self.failed_clusters.contains(&cluster) {
            self.failed_clusters.push(cluster);
        }
    }

    /// A successful fetch of `groups`.
    #[must_use]
    pub fn groups(groups: Vec<PlaylistGroup>) -> Self { Self { groups, ..Self::default() } }

    /// A fetch that produced nothing and failed for one reason.
    #[must_use]
    pub fn failed(error: TuliproxError) -> Self { Self { errors: vec![error], ..Self::default() } }

    /// A provider that has nothing to do for this input — a batch input whose members are
    /// fetched individually, say. Distinct from a failure.
    #[must_use]
    pub fn nothing_to_do() -> Self { Self::default() }

    #[must_use]
    pub fn with_errors(mut self, errors: Vec<TuliproxError>) -> Self {
        self.errors = errors;
        self
    }

    #[must_use]
    pub fn with_completed_clusters(mut self, clusters: Vec<XtreamCluster>) -> Self {
        self.completed_clusters = clusters;
        self
    }

    #[must_use]
    pub fn with_quality_acceptances(mut self, quality_acceptances: Vec<ClusterUpdateAcceptance>) -> Self {
        self.quality_acceptances = quality_acceptances;
        self
    }

    #[must_use]
    pub fn with_quality_rejections(mut self, quality_rejections: Vec<ClusterUpdateRejection>) -> Self {
        self.quality_rejections = quality_rejections;
        self
    }

    #[must_use]
    pub fn with_force_updates(mut self, force_updates: Vec<ClusterForceUpdate>) -> Self {
        self.force_updates = force_updates;
        self
    }

    #[must_use]
    pub fn persisted(mut self, persisted: bool) -> Self {
        self.persisted = persisted;
        self
    }

    #[must_use]
    pub fn partial(mut self, partial: bool) -> Self {
        self.partial = partial;
        self
    }

    /// Whether the fetch completed without technical errors. A fetch that produced no groups
    /// and no errors counts as successful — an empty catalog is a legitimate answer. Quality
    /// rejections are completed, nonfatal decisions and therefore do not make this false.
    #[must_use]
    pub fn is_ok(&self) -> bool { self.errors.is_empty() && !self.partial }

    /// The failure that most deserves attention, or `None` when there was none.
    ///
    /// This is the question the dispatcher could not previously ask: providers reported
    /// failure in two incompatible error types, so every error was counted, logged and
    /// treated identically whether it was a timeout or a malformed portal URL.
    #[must_use]
    pub fn error_kind(&self) -> Option<ProviderErrorKind> { ProviderErrorKind::worst_of(&self.errors) }

    /// Whether re-running this fetch unchanged could plausibly succeed. False when there
    /// was nothing to retry.
    #[must_use]
    pub fn is_retryable(&self) -> bool { self.error_kind().is_some_and(ProviderErrorKind::is_retryable) }

    /// Whether the fetch failed for a reason no amount of retrying will fix.
    #[must_use]
    pub fn needs_operator(&self) -> bool { self.error_kind().is_some_and(ProviderErrorKind::needs_operator) }
}

/// Everything every provider needs, and nothing that only one of them does.
///
/// Provider-specific inputs — the event sink, the Stalker refresh mode — belong to the
/// provider value, which the dispatcher builds per input.
pub struct PlaylistFetchRequest<'a> {
    pub app_config: &'a Arc<AppConfig>,
    pub config: &'a Arc<Config>,
    pub client: &'a reqwest::Client,
    pub http_clients: Option<&'a Arc<HttpClients>>,
    pub input: &'a ConfigInput,
    /// Which Xtream clusters still need fetching. `None` means "whatever the input
    /// allows"; providers that have no clusters ignore it.
    pub xtream_clusters: Option<&'a [XtreamCluster]>,
    /// Request-local quality behavior for playlist updates. Direct provider
    /// callers do not construct this request and retain their own scope.
    pub update_quality: UpdateQualityPolicy,
}

impl PlaylistFetchRequest<'_> {
    /// Selects the client for `selection` when `http_clients` is available.
    pub fn client_for_selection(&self, selection: &ProxySelection) -> Result<Cow<'_, reqwest::Client>, TuliproxError> {
        HttpClients::resolve_default_client(self.http_clients, self.client, selection)
    }

    /// Proxy assignments of this fetch, if a client bundle is available.
    pub fn proxies(&self) -> Option<&tuliprox_core::model::ProxyManager> {
        self.http_clients.map(|clients| clients.proxy_manager.as_ref())
    }

    /// Client and proxy identity of the account this input stands for, both from one snapshot.
    ///
    /// The identity names the proxy definition behind the client, so a cache keyed by it never
    /// pairs a client with a definition from another reload.
    pub fn routed_client_for_input(&self) -> Result<(Cow<'_, reqwest::Client>, Arc<str>), TuliproxError> {
        let Some(clients) = self.http_clients else {
            return Ok((Cow::Borrowed(self.client), Arc::from("default")));
        };
        let route = clients.proxy_manager.snapshot().route_for_account(self.input, None)?;
        let client = if matches!(route.selection, ProxySelection::Default) {
            Cow::Borrowed(self.client)
        } else {
            Cow::Owned(route.client().clone())
        };
        Ok((client, route.fingerprint))
    }

    /// Selects the client for the account this input stands for.
    pub fn client_for_input(&self) -> Result<Cow<'_, reqwest::Client>, TuliproxError> {
        let selection = HttpClients::selection_for_input(self.http_clients, self.input);
        self.client_for_selection(&selection)
    }
}

/// Fetch one input's playlist.
pub trait PlaylistProvider {
    /// A short name for this provider, for logs and errors.
    fn name(&self) -> &'static str;

    fn fetch(&self, request: &PlaylistFetchRequest<'_>) -> impl Future<Output = PlaylistFetch> + Send;
}

/// Plain M3U playlist over HTTP or from a file.
#[derive(Debug, Clone, Copy, Default)]
pub struct M3uProvider;

impl PlaylistProvider for M3uProvider {
    fn name(&self) -> &'static str { "m3u" }

    async fn fetch(&self, request: &PlaylistFetchRequest<'_>) -> PlaylistFetch {
        let (groups, errors) = crate::m3u::download_m3u_playlist_for_update_with_clients(
            request.app_config,
            request.client,
            request.http_clients,
            request.config,
            request.input,
        )
        .await;
        PlaylistFetch::groups(groups).with_errors(errors)
    }
}

/// Xtream Codes player API. Carries the event sink because account state — expiry,
/// suspension — is discovered during login and published as it is found.
pub struct XtreamProvider<'e, E> {
    events: &'e E,
}

impl<'e, E> XtreamProvider<'e, E> {
    pub fn new(events: &'e E) -> Self { Self { events } }
}

impl<E: shared::model::EventSink> PlaylistProvider for XtreamProvider<'_, E> {
    fn name(&self) -> &'static str { "xtream" }

    async fn fetch(&self, request: &PlaylistFetchRequest<'_>) -> PlaylistFetch {
        crate::xtream::download_xtream_playlist_with_clients(
            request.app_config,
            request.client,
            request.http_clients,
            self.events,
            request.input,
            request.xtream_clusters,
            request.update_quality,
        )
        .await
    }
}

/// A provider that is configured but cannot fetch — a catalog importer that does not exist
/// yet, or a staged input that reached the dispatcher without being resolved.
///
/// Modelled as a provider rather than as a `match` arm returning a hand-built error so
/// that "this input type produces nothing, and here is why" is one thing with one shape.
pub struct UnsupportedProvider {
    name: &'static str,
    reason: String,
}

impl UnsupportedProvider {
    #[must_use]
    pub fn new(name: &'static str, reason: impl Into<String>) -> Self { Self { name, reason: reason.into() } }
}

impl PlaylistProvider for UnsupportedProvider {
    fn name(&self) -> &'static str { self.name }

    fn fetch(&self, _request: &PlaylistFetchRequest<'_>) -> impl Future<Output = PlaylistFetch> {
        std::future::ready(PlaylistFetch::failed(TuliproxError::Download(self.reason.clone())))
    }
}

/// A provider whose members are fetched individually elsewhere; fetching the container
/// itself is a no-op rather than an error.
#[derive(Debug, Clone, Copy, Default)]
pub struct BatchContainerProvider;

impl PlaylistProvider for BatchContainerProvider {
    fn name(&self) -> &'static str { "batch" }

    fn fetch(&self, _request: &PlaylistFetchRequest<'_>) -> impl Future<Output = PlaylistFetch> {
        std::future::ready(PlaylistFetch::nothing_to_do())
    }
}

#[cfg(test)]
mod tests {
    use super::PlaylistFetch;
    use shared::{error::TuliproxError, model::XtreamCluster};
    use tuliprox_core::model::ClusterUpdateRejection;

    #[test]
    fn an_empty_catalog_is_a_success_not_a_failure() {
        let fetch = PlaylistFetch::groups(Vec::new());
        assert!(fetch.is_ok());
        assert!(fetch.groups.is_empty());
    }

    #[test]
    fn a_partial_fetch_is_not_reported_as_ok_even_without_errors() {
        // The resumable Stalker refresh returns rows it has, with more to come; treating
        // that as a complete result would cache a half-catalog.
        assert!(!PlaylistFetch::groups(Vec::new()).partial(true).is_ok());
    }

    #[test]
    fn a_failed_fetch_carries_its_reason() {
        let fetch = PlaylistFetch::failed(TuliproxError::Download("portal unreachable".to_string()));
        assert!(!fetch.is_ok());
        assert_eq!(fetch.errors.len(), 1);
        assert!(!fetch.persisted);
    }

    #[test]
    fn nothing_to_do_is_distinct_from_failure() {
        let fetch = PlaylistFetch::nothing_to_do();
        assert!(fetch.is_ok(), "a batch container producing nothing must not fail its input");
        assert_eq!(fetch.error_kind(), None);
    }

    #[test]
    fn a_blip_is_retryable_and_a_bad_config_is_not() {
        let blip = PlaylistFetch::failed(TuliproxError::Download("timeout".to_string()));
        assert!(blip.is_retryable());
        assert!(!blip.needs_operator());

        let misconfigured = PlaylistFetch::failed(TuliproxError::ConfigInput("bad portal url".to_string()));
        assert!(!misconfigured.is_retryable(), "retrying a bad URL forever helps nobody");
        assert!(misconfigured.needs_operator());
    }

    #[test]
    fn a_fetch_is_judged_on_its_worst_failure() {
        let fetch = PlaylistFetch::groups(Vec::new()).with_errors(vec![
            TuliproxError::Download("timeout".to_string()),
            TuliproxError::ConfigInput("bad portal url".to_string()),
        ]);
        assert!(fetch.needs_operator(), "one blip must not hide a config problem");
        assert!(!fetch.is_retryable());
    }

    #[test]
    fn a_quality_rejection_is_not_a_technical_fetch_failure() {
        let rejection = ClusterUpdateRejection {
            cluster: XtreamCluster::Video,
            current_count: 12_543,
            candidate_count: 217,
            threshold: 90,
            quality: 1,
        };
        let fetch = PlaylistFetch::groups(Vec::new()).with_quality_rejections(vec![rejection]);

        assert!(fetch.is_ok());
        assert!(fetch.errors.is_empty());
        assert!(!fetch.partial);
        assert_eq!(fetch.quality_rejections, vec![rejection]);
    }
}
