use crate::{
    defaults::{
        default_as_true, default_catchup_session_ttl_secs, default_cleanup_queue_capacity, default_grace_period_millis,
        default_grace_period_timeout_secs, default_hls_session_ttl_secs, default_provider_affinity_ttl_secs,
        default_recent_eviction_reentry_ttl_ms, default_shared_burst_buffer_mb, default_shared_burst_secs,
        default_shared_subscriber_idle_timeout_secs, default_stream_buffer_max_bytes_mb, is_cluster_optional,
        is_default_catchup_session_ttl_secs, is_default_cleanup_queue_capacity, is_default_grace_period_millis,
        is_default_grace_period_timeout_secs, is_default_hls_session_ttl_secs, is_default_provider_affinity_ttl_secs,
        is_default_recent_eviction_reentry_ttl_ms, is_default_shared_burst_buffer_mb, is_default_shared_burst_secs,
        is_default_shared_subscriber_idle_timeout_secs, is_default_stream_buffer_max_bytes_mb, is_false, is_true,
        MAX_PROVIDER_AFFINITY_TTL_SECS,
    },
    error::TuliproxError,
    model::{ClusterFlags, PlaylistItemType},
    utils::{is_blank_optional_string, parse_to_kbps},
};

const STREAM_QUEUE_SIZE: usize = 1024; // mpsc channel holding messages. with 8192byte chunks and 2Mbit/s approx 8MB
const MIN_SHARED_BURST_BUFFER_MB: u64 = 1;

#[derive(
    Debug,
    Copy,
    Clone,
    serde::Serialize,
    serde::Deserialize,
    PartialEq,
    Eq,
    Hash,
    strum_macros::Display,
    strum_macros::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case", ascii_case_insensitive)]
pub enum AdmissionStrategy {
    EvictUserSameIpOldest,
    EvictUserSameIpLatest,
    EvictUserOldest,
    EvictUserLatest,
    GraceInstantStream,
    GraceHoldStream,
}

impl AdmissionStrategy {
    pub fn is_grace(&self) -> bool { matches!(self, Self::GraceInstantStream | Self::GraceHoldStream) }

    pub fn is_grace_hold(&self) -> bool { matches!(self, Self::GraceHoldStream) }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StreamBufferConfigDto {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub size: usize,
    /// Byte-level backpressure cap for the buffered provider stream, in MiB.
    #[serde(
        default = "default_stream_buffer_max_bytes_mb",
        skip_serializing_if = "is_default_stream_buffer_max_bytes_mb"
    )]
    pub max_bytes_mb: u64,
    /// Clusters the ring buffer applies to. Absent means all clusters; an empty list buffers nothing.
    /// Catch-up counts as VOD.
    #[serde(default, skip_serializing_if = "is_cluster_optional")]
    pub clusters: Option<ClusterFlags>,
}

impl Default for StreamBufferConfigDto {
    fn default() -> Self {
        Self { enabled: false, size: 0, max_bytes_mb: default_stream_buffer_max_bytes_mb(), clusters: None }
    }
}

impl StreamBufferConfigDto {
    pub fn is_empty(&self) -> bool {
        !self.enabled
            && self.size == 0
            && self.max_bytes_mb == default_stream_buffer_max_bytes_mb()
            && is_cluster_optional(&self.clusters)
    }

    /// Whether the ring buffer applies to an item type. Catch-up maps to the VOD cluster.
    pub fn is_enabled_for(&self, item_type: PlaylistItemType) -> bool {
        self.is_enabled_for_cluster(item_type.cluster())
    }

    /// Whether the ring buffer applies to a playback cluster.
    pub fn is_enabled_for_cluster(&self, cluster: crate::model::XtreamCluster) -> bool {
        self.enabled && self.clusters.is_none_or(|clusters| clusters.has_xtream_cluster(cluster))
    }
    fn prepare(&mut self) -> Result<(), TuliproxError> {
        if self.enabled && self.size == 0 {
            self.size = STREAM_QUEUE_SIZE;
        }
        if self.max_bytes_mb == 0 {
            return Err(TuliproxError::ConfigStream("`buffer.max_bytes_mb` must be at least 1 MB".to_string()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StreamConfigDto {
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub retry: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub metrics_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffer: Option<StreamBufferConfigDto>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub throttle: Option<String>,
    #[serde(default = "default_grace_period_millis", skip_serializing_if = "is_default_grace_period_millis")]
    pub grace_period_millis: u64,
    #[serde(
        default = "default_grace_period_timeout_secs",
        skip_serializing_if = "is_default_grace_period_timeout_secs"
    )]
    pub grace_period_timeout_secs: u64,
    /// If true (default), wait for a grace period check before streaming.
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub grace_period_hold_stream: bool,
    #[serde(default = "default_hls_session_ttl_secs", skip_serializing_if = "is_default_hls_session_ttl_secs")]
    pub hls_session_ttl_secs: u64,
    #[serde(default = "default_catchup_session_ttl_secs", skip_serializing_if = "is_default_catchup_session_ttl_secs")]
    pub catchup_session_ttl_secs: u64,
    /// Seconds a playback keeps preferring its provider after its last confirmed media,
    /// on top of the reconnect window. Holds no capacity; `0` ties affinity to the lease.
    #[serde(
        default = "default_provider_affinity_ttl_secs",
        skip_serializing_if = "is_default_provider_affinity_ttl_secs"
    )]
    pub provider_affinity_ttl_secs: u64,
    /// If true (default), proxied live HLS entry requests whose upstream returns a media
    /// playlist answer with a single-variant master playlist pointing at a sealed token URL,
    /// so playlist refreshes keep their playback owner across client IP changes.
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub hls_wrap_media_playlist: bool,
    #[serde(default, skip)]
    pub throttle_kbps: u64,
    #[serde(default = "default_shared_burst_buffer_mb", skip_serializing_if = "is_default_shared_burst_buffer_mb")]
    pub shared_burst_buffer_mb: u64,
    /// Minimum seconds a new viewer of a running shared live stream starts behind live.
    /// Playback aligns to a random access point at least this old; `0` sends the whole buffer.
    /// A fresh shared start and a failover group start begin at the first random access point
    /// at once, and the player buffers the provider start-up burst; a member switch inside a
    /// running group keeps the live edge trim against this target.
    #[serde(default = "default_shared_burst_secs", skip_serializing_if = "is_default_shared_burst_secs")]
    pub shared_burst_secs: u64,
    /// Idle timeout in seconds after which a shared-stream subscriber that consumed no data is dropped.
    #[serde(
        default = "default_shared_subscriber_idle_timeout_secs",
        skip_serializing_if = "is_default_shared_subscriber_idle_timeout_secs"
    )]
    pub shared_subscriber_idle_timeout_secs: u64,
    /// Upper bound on concurrently living cleanup owners (open request bodies and shared
    /// subscribers). Requests beyond this are rejected with a bounded error instead of
    /// growing memory without limit.
    #[serde(default = "default_cleanup_queue_capacity", skip_serializing_if = "is_default_cleanup_queue_capacity")]
    pub cleanup_queue_capacity: usize,
    #[serde(
        default = "default_recent_eviction_reentry_ttl_ms",
        skip_serializing_if = "is_default_recent_eviction_reentry_ttl_ms"
    )]
    pub recent_eviction_reentry_ttl_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission_strategies: Option<Vec<AdmissionStrategy>>,
}

impl Default for StreamConfigDto {
    fn default() -> Self {
        StreamConfigDto {
            retry: true,
            metrics_enabled: false,
            buffer: None,
            throttle: None,
            grace_period_millis: default_grace_period_millis(),
            grace_period_timeout_secs: default_grace_period_timeout_secs(),
            throttle_kbps: 0,
            shared_burst_buffer_mb: default_shared_burst_buffer_mb(),
            shared_burst_secs: default_shared_burst_secs(),
            shared_subscriber_idle_timeout_secs: default_shared_subscriber_idle_timeout_secs(),
            cleanup_queue_capacity: default_cleanup_queue_capacity(),
            recent_eviction_reentry_ttl_ms: default_recent_eviction_reentry_ttl_ms(),
            grace_period_hold_stream: true,
            hls_session_ttl_secs: default_hls_session_ttl_secs(),
            catchup_session_ttl_secs: default_catchup_session_ttl_secs(),
            provider_affinity_ttl_secs: default_provider_affinity_ttl_secs(),
            hls_wrap_media_playlist: true,
            admission_strategies: None,
        }
    }
}

impl StreamConfigDto {
    pub fn is_empty(&self) -> bool {
        self.retry
            && !self.metrics_enabled
            && (self.buffer.is_none() || self.buffer.as_ref().is_some_and(StreamBufferConfigDto::is_empty))
            && (self.throttle.is_none() || self.throttle.as_ref().is_some_and(std::string::String::is_empty))
            && self.grace_period_millis == default_grace_period_millis()
            && self.grace_period_timeout_secs == default_grace_period_timeout_secs()
            && self.throttle_kbps == 0
            && self.shared_burst_buffer_mb == default_shared_burst_buffer_mb()
            && self.shared_burst_secs == default_shared_burst_secs()
            && self.shared_subscriber_idle_timeout_secs == default_shared_subscriber_idle_timeout_secs()
            && self.cleanup_queue_capacity == default_cleanup_queue_capacity()
            && self.recent_eviction_reentry_ttl_ms == default_recent_eviction_reentry_ttl_ms()
            && self.grace_period_hold_stream
            && self.hls_session_ttl_secs == default_hls_session_ttl_secs()
            && self.catchup_session_ttl_secs == default_catchup_session_ttl_secs()
            && self.provider_affinity_ttl_secs == default_provider_affinity_ttl_secs()
            && self.hls_wrap_media_playlist
            && self.admission_strategies.is_none()
    }

    pub(crate) fn prepare(&mut self) -> Result<(), TuliproxError> {
        if let Some(buffer) = self.buffer.as_mut() {
            buffer.prepare()?;
        }
        if let Some(throttle) = &self.throttle {
            parse_to_kbps(throttle).map_err(TuliproxError::ConfigStream)?;
        } else {
            self.throttle_kbps = 0;
        }

        if self.grace_period_millis > 0 {
            if self.grace_period_timeout_secs == 0 {
                let triple_ms = self.grace_period_millis.saturating_mul(3);
                self.grace_period_timeout_secs = std::cmp::max(1, triple_ms.div_ceil(1000));
            } else if self.grace_period_millis / 1000 > self.grace_period_timeout_secs {
                return Err(TuliproxError::ConfigStream(format!(
                    "Grace time period timeout {} sec should be more than grace time period {} ms",
                    self.grace_period_timeout_secs, self.grace_period_millis
                )));
            }
        }

        if self.shared_burst_buffer_mb < MIN_SHARED_BURST_BUFFER_MB {
            return Err(TuliproxError::ConfigStream(format!(
                "`shared_burst_buffer_mb` must be at least {MIN_SHARED_BURST_BUFFER_MB} MB"
            )));
        }

        if self.shared_subscriber_idle_timeout_secs == 0 {
            return Err(TuliproxError::ConfigStream(
                "`shared_subscriber_idle_timeout_secs` must be at least 1 second".to_string(),
            ));
        }

        if self.cleanup_queue_capacity == 0 {
            return Err(TuliproxError::ConfigStream("`cleanup_queue_capacity` must be at least 1".to_string()));
        }

        if self.provider_affinity_ttl_secs > MAX_PROVIDER_AFFINITY_TTL_SECS {
            return Err(TuliproxError::ConfigStream(format!(
                "`provider_affinity_ttl_secs` must not exceed {MAX_PROVIDER_AFFINITY_TTL_SECS} seconds"
            )));
        }

        if let Some(strategies) = &self.admission_strategies {
            if let Err(err) = validate_admission_strategies(strategies, self.grace_period_millis) {
                return Err(TuliproxError::ConfigStream(err));
            }
        }

        Ok(())
    }
}

fn validate_admission_strategies(strategies: &[AdmissionStrategy], grace_period_millis: u64) -> Result<(), String> {
    use std::collections::HashSet;
    use AdmissionStrategy::{GraceHoldStream, GraceInstantStream};

    let mut seen = HashSet::new();
    for s in strategies {
        if !seen.insert(*s) {
            return Err(format!(
                "Duplicate admission strategy: {}",
                serde_json::to_string(s).unwrap_or_default().trim_matches('"')
            ));
        }
    }

    let has_instant = strategies.iter().any(|s| matches!(s, GraceInstantStream));
    let has_hold = strategies.iter().any(|s| matches!(s, GraceHoldStream));
    if has_instant && has_hold {
        return Err("admission_strategies: grace_instant_stream and grace_hold_stream are mutually exclusive".into());
    }

    if grace_period_millis == 0 && (has_instant || has_hold) {
        return Err("admission_strategies: grace strategies require grace_period_millis > 0".into());
    }

    validate_admission_strategy_order(strategies)?;

    Ok(())
}

pub fn is_valid_admission_strategy_order(strategies: &[AdmissionStrategy]) -> bool {
    validate_admission_strategy_order(strategies).is_ok()
}

pub fn validate_admission_strategy_order(strategies: &[AdmissionStrategy]) -> Result<(), String> {
    use AdmissionStrategy::{EvictUserLatest, EvictUserOldest, EvictUserSameIpLatest, EvictUserSameIpOldest};

    fn strategy_index(strategies: &[AdmissionStrategy], strategy: AdmissionStrategy) -> Option<usize> {
        strategies.iter().position(|candidate| *candidate == strategy)
    }

    for broader in [EvictUserOldest, EvictUserLatest] {
        if let Some(broader_idx) = strategy_index(strategies, broader) {
            for narrower in [EvictUserSameIpOldest, EvictUserSameIpLatest] {
                if let Some(narrower_idx) = strategy_index(strategies, narrower) {
                    if broader_idx < narrower_idx {
                        let broader_name =
                            serde_json::to_string(&broader).unwrap_or_default().trim_matches('"').to_string();
                        let narrower_name =
                            serde_json::to_string(&narrower).unwrap_or_default().trim_matches('"').to_string();
                        return Err(format!(
                            "admission_strategies: {broader_name} must not appear before {narrower_name} because the later rule would be shadowed"
                        ));
                    }
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_burst_secs_defaults_and_round_trips() -> Result<(), serde_json::Error> {
        let dto: StreamConfigDto = serde_json::from_str("{}")?;
        assert_eq!(dto.shared_burst_secs, 10);
        assert!(dto.is_empty());
        assert!(!serde_json::to_string(&dto)?.contains("shared_burst_secs"));

        let dto: StreamConfigDto = serde_json::from_str(r#"{"shared_burst_secs":0}"#)?;
        assert_eq!(dto.shared_burst_secs, 0);
        assert!(!dto.is_empty());
        assert!(serde_json::to_string(&dto)?.contains("\"shared_burst_secs\":0"));
        Ok(())
    }

    #[test]
    fn test_empty_list_accepted() {
        let mut dto = StreamConfigDto { admission_strategies: Some(vec![]), ..StreamConfigDto::default() };
        assert!(dto.prepare().is_ok());
    }

    #[test]
    fn provider_affinity_ttl_defaults_and_round_trips() -> Result<(), serde_json::Error> {
        let dto: StreamConfigDto = serde_json::from_str("{}")?;
        assert_eq!(dto.provider_affinity_ttl_secs, 120);
        assert!(dto.is_empty());
        assert!(!serde_json::to_string(&dto)?.contains("provider_affinity_ttl_secs"));

        let dto: StreamConfigDto = serde_json::from_str(r#"{"provider_affinity_ttl_secs":0}"#)?;
        assert_eq!(dto.provider_affinity_ttl_secs, 0);
        assert!(!dto.is_empty());
        assert!(serde_json::to_string(&dto)?.contains("\"provider_affinity_ttl_secs\":0"));
        Ok(())
    }

    #[test]
    fn hls_wrap_media_playlist_defaults_to_true_and_disabling_is_not_empty() -> Result<(), serde_json::Error> {
        let dto: StreamConfigDto = serde_json::from_str("{}")?;
        assert!(dto.hls_wrap_media_playlist);
        assert!(!serde_json::to_string(&dto)?.contains("hls_wrap_media_playlist"));

        let dto: StreamConfigDto = serde_json::from_str(r#"{"hls_wrap_media_playlist":false}"#)?;
        assert!(!dto.hls_wrap_media_playlist);
        assert!(!dto.is_empty());
        assert!(serde_json::to_string(&dto)?.contains("\"hls_wrap_media_playlist\":false"));
        Ok(())
    }

    #[test]
    fn provider_affinity_ttl_is_bounded() {
        let mut dto = StreamConfigDto { provider_affinity_ttl_secs: u64::MAX, ..StreamConfigDto::default() };
        assert!(dto.prepare().is_err());
        let mut dto = StreamConfigDto {
            provider_affinity_ttl_secs: MAX_PROVIDER_AFFINITY_TTL_SECS,
            ..StreamConfigDto::default()
        };
        assert!(dto.prepare().is_ok());
    }

    #[test]
    fn test_none_strategies_accepted() {
        let mut dto = StreamConfigDto::default();
        assert!(dto.prepare().is_ok());
    }

    #[test]
    fn test_duplicate_rejected() {
        let mut dto = StreamConfigDto {
            admission_strategies: Some(vec![
                AdmissionStrategy::EvictUserSameIpOldest,
                AdmissionStrategy::EvictUserSameIpOldest,
            ]),
            ..StreamConfigDto::default()
        };
        let err = dto.prepare().unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("Duplicate admission strategy"), "msg: {msg}");
    }

    #[test]
    fn test_mutually_exclusive_grace_rejected() {
        let mut dto = StreamConfigDto {
            admission_strategies: Some(vec![AdmissionStrategy::GraceInstantStream, AdmissionStrategy::GraceHoldStream]),
            ..StreamConfigDto::default()
        };
        let err = dto.prepare().unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("mutually exclusive"), "msg: {msg}");
    }

    #[test]
    fn test_valid_ordered_subset_accepted() {
        let mut dto = StreamConfigDto {
            admission_strategies: Some(vec![AdmissionStrategy::EvictUserOldest, AdmissionStrategy::GraceHoldStream]),
            ..StreamConfigDto::default()
        };
        assert!(dto.prepare().is_ok());
    }

    #[test]
    fn test_safe_ordering_same_ip_oldest_before_oldest_accepted() {
        let mut dto = StreamConfigDto {
            admission_strategies: Some(vec![
                AdmissionStrategy::EvictUserSameIpOldest,
                AdmissionStrategy::EvictUserOldest,
            ]),
            ..StreamConfigDto::default()
        };
        assert!(dto.prepare().is_ok());
    }

    #[test]
    fn test_safe_ordering_same_ip_latest_before_latest_accepted() {
        let mut dto = StreamConfigDto {
            admission_strategies: Some(vec![
                AdmissionStrategy::EvictUserSameIpLatest,
                AdmissionStrategy::EvictUserLatest,
            ]),
            ..StreamConfigDto::default()
        };
        assert!(dto.prepare().is_ok());
    }

    #[test]
    fn test_grace_strategy_requires_positive_grace_period() {
        let mut dto = StreamConfigDto {
            grace_period_millis: 0,
            admission_strategies: Some(vec![AdmissionStrategy::GraceHoldStream]),
            ..StreamConfigDto::default()
        };
        let err = dto.prepare().unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("grace_period_millis"), "msg: {msg}");
    }

    #[test]
    fn test_shadowed_same_ip_oldest_order_rejected() {
        let mut dto = StreamConfigDto {
            admission_strategies: Some(vec![
                AdmissionStrategy::EvictUserOldest,
                AdmissionStrategy::EvictUserSameIpOldest,
            ]),
            ..StreamConfigDto::default()
        };
        let err = dto.prepare().unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("shadowed"), "msg: {msg}");
    }

    #[test]
    fn test_shadowed_same_ip_latest_order_rejected() {
        let mut dto = StreamConfigDto {
            admission_strategies: Some(vec![
                AdmissionStrategy::EvictUserLatest,
                AdmissionStrategy::EvictUserSameIpLatest,
            ]),
            ..StreamConfigDto::default()
        };
        let err = dto.prepare().unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("shadowed"), "msg: {msg}");
    }

    #[test]
    fn test_cross_order_pair_with_different_selection_policy_is_rejected() {
        let mut dto = StreamConfigDto {
            admission_strategies: Some(vec![
                AdmissionStrategy::EvictUserOldest,
                AdmissionStrategy::EvictUserSameIpLatest,
            ]),
            ..StreamConfigDto::default()
        };
        let err = dto.prepare().unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("shadowed"), "msg: {msg}");
    }

    #[test]
    fn test_single_strategy_accepted() {
        for s in [
            AdmissionStrategy::EvictUserSameIpOldest,
            AdmissionStrategy::EvictUserSameIpLatest,
            AdmissionStrategy::EvictUserOldest,
            AdmissionStrategy::EvictUserLatest,
            AdmissionStrategy::GraceInstantStream,
            AdmissionStrategy::GraceHoldStream,
        ] {
            let mut dto = StreamConfigDto { admission_strategies: Some(vec![s]), ..StreamConfigDto::default() };
            assert!(dto.prepare().is_ok(), "Failed for {s:?}");
        }
    }

    #[test]
    fn test_is_empty_with_strategies() {
        let dto = StreamConfigDto {
            admission_strategies: Some(vec![AdmissionStrategy::GraceInstantStream]),
            ..StreamConfigDto::default()
        };

        assert!(!dto.is_empty());
    }

    #[test]
    fn test_is_empty_with_explicit_empty_strategy_list() {
        let dto = StreamConfigDto { admission_strategies: Some(vec![]), ..StreamConfigDto::default() };
        assert!(!dto.is_empty());
    }

    #[test]
    fn test_explicit_empty_strategy_list_serializes() {
        let dto = StreamConfigDto { admission_strategies: Some(vec![]), ..StreamConfigDto::default() };

        let serialized = serde_json::to_string(&dto).unwrap_or_default();
        assert!(serialized.contains("admission_strategies"), "serialized: {serialized}");
    }

    #[test]
    fn buffer_without_clusters_applies_to_every_cluster() -> Result<(), serde_json::Error> {
        let dto: StreamBufferConfigDto = serde_json::from_str(r#"{"enabled":true,"size":2048}"#)?;
        assert_eq!(dto.clusters, None);
        assert!(dto.is_enabled_for(PlaylistItemType::Live));
        assert!(dto.is_enabled_for(PlaylistItemType::Video));
        assert!(dto.is_enabled_for(PlaylistItemType::Series));
        assert!(dto.is_enabled_for(PlaylistItemType::Catchup));
        assert!(dto.is_enabled_for(PlaylistItemType::LiveHls));
        Ok(())
    }

    #[test]
    fn buffer_live_only_skips_vod_series_and_catchup() -> Result<(), serde_json::Error> {
        let dto: StreamBufferConfigDto = serde_json::from_str(r#"{"enabled":true,"size":2048,"clusters":["live"]}"#)?;
        assert_eq!(dto.clusters, Some(ClusterFlags::Live));
        assert!(dto.is_enabled_for(PlaylistItemType::Live));
        assert!(dto.is_enabled_for(PlaylistItemType::LiveHls));
        assert!(!dto.is_enabled_for(PlaylistItemType::Video));
        assert!(!dto.is_enabled_for(PlaylistItemType::Series));
        assert!(!dto.is_enabled_for(PlaylistItemType::Catchup));
        Ok(())
    }

    #[test]
    fn buffer_vod_only_includes_catchup() -> Result<(), serde_json::Error> {
        let dto: StreamBufferConfigDto = serde_json::from_str(r#"{"enabled":true,"size":2048,"clusters":"[vod]"}"#)?;
        assert_eq!(dto.clusters, Some(ClusterFlags::Vod));
        assert!(!dto.is_enabled_for(PlaylistItemType::Live));
        assert!(dto.is_enabled_for(PlaylistItemType::Video));
        assert!(dto.is_enabled_for(PlaylistItemType::Catchup));
        assert!(!dto.is_enabled_for(PlaylistItemType::Series));
        assert!(!dto.is_enabled_for(PlaylistItemType::LocalSeries));
        Ok(())
    }

    #[test]
    fn buffer_empty_cluster_list_buffers_nothing() -> Result<(), serde_json::Error> {
        let dto: StreamBufferConfigDto = serde_json::from_str(r#"{"enabled":true,"size":2048,"clusters":[]}"#)?;
        assert_eq!(dto.clusters, Some(ClusterFlags::empty()));
        assert!(!dto.is_enabled_for(PlaylistItemType::Live));
        assert!(!dto.is_enabled_for(PlaylistItemType::Video));
        assert!(!dto.is_enabled_for(PlaylistItemType::Series));
        assert!(!dto.is_enabled_for(PlaylistItemType::Catchup));
        Ok(())
    }

    #[test]
    fn buffer_clusters_default_omits_and_restricted_serializes() -> Result<(), serde_json::Error> {
        let dto = StreamBufferConfigDto { enabled: true, size: 2048, ..StreamBufferConfigDto::default() };
        assert!(!serde_json::to_string(&dto)?.contains("clusters"));

        let dto = StreamBufferConfigDto { clusters: Some(ClusterFlags::all()), ..dto.clone() };
        assert!(!serde_json::to_string(&dto)?.contains("clusters"));

        let dto = StreamBufferConfigDto { clusters: Some(ClusterFlags::Live), ..dto };
        let serialized = serde_json::to_string(&dto)?;
        assert!(serialized.contains("\"clusters\":\"[live]\""), "serialized: {serialized}");
        assert!(!dto.is_empty());

        let dto =
            StreamBufferConfigDto { enabled: false, size: 0, clusters: Some(ClusterFlags::Live), ..Default::default() };
        assert!(!dto.is_empty());
        Ok(())
    }
}
