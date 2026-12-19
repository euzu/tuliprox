use crate::model::macros;
use shared::{
    defaults::DEFAULT_RECENT_EVICTION_REENTRY_TTL_MS,
    model::{AdmissionStrategy, ClusterFlags, PlaylistItemType, StreamBufferConfigDto, StreamConfigDto, XtreamCluster},
    utils::parse_to_kbps,
};
use std::time::Duration;
use tuliprox_mpegts::transport_stream_buffer::TransportStreamBuffer;

#[derive(Debug, Clone)]
pub struct StreamBufferConfig {
    pub enabled: bool,
    pub size: usize,
    pub max_bytes_mb: u64,
    /// Clusters the ring buffer applies to. `None` means all clusters.
    pub clusters: Option<ClusterFlags>,
}

impl StreamBufferConfig {
    /// Whether the ring buffer applies to an item type. Catch-up counts as VOD.
    pub fn is_enabled_for(&self, item_type: PlaylistItemType) -> bool {
        self.is_enabled_for_cluster(item_type.cluster())
    }

    /// Whether the ring buffer applies to a playback cluster.
    pub fn is_enabled_for_cluster(&self, cluster: XtreamCluster) -> bool {
        self.enabled && self.clusters.is_none_or(|clusters| clusters.has_xtream_cluster(cluster))
    }
}

macros::from_impl!(StreamBufferConfig);
impl From<&StreamBufferConfigDto> for StreamBufferConfig {
    fn from(dto: &StreamBufferConfigDto) -> Self {
        Self { enabled: dto.enabled, size: dto.size, max_bytes_mb: dto.max_bytes_mb, clusters: dto.clusters }
    }
}

impl From<&StreamBufferConfig> for StreamBufferConfigDto {
    fn from(dto: &StreamBufferConfig) -> Self {
        Self { enabled: dto.enabled, size: dto.size, max_bytes_mb: dto.max_bytes_mb, clusters: dto.clusters }
    }
}

#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct StreamConfig {
    pub retry: bool,
    pub metrics_enabled: bool,
    pub buffer: Option<StreamBufferConfig>,
    pub grace_period_millis: u64,
    pub grace_period_timeout_secs: u64,
    pub grace_period_hold_stream: bool,
    pub hls_session_ttl_secs: u64,
    pub catchup_session_ttl_secs: u64,
    pub provider_affinity_ttl_secs: u64,
    pub hls_wrap_media_playlist: bool,
    pub throttle_str: Option<String>,
    pub throttle_kbps: u64,
    pub shared_burst_buffer_mb: u64,
    pub shared_burst_secs: u64,
    pub shared_subscriber_idle_timeout_secs: u64,
    pub cleanup_queue_capacity: usize,
    pub recent_eviction_reentry_ttl: Duration,
    pub admission_strategies: Option<Vec<AdmissionStrategy>>,
}

macros::from_impl!(StreamConfig);
impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            retry: true,
            metrics_enabled: false,
            buffer: None,
            grace_period_millis: 2000,
            grace_period_timeout_secs: 4,
            grace_period_hold_stream: true,
            hls_session_ttl_secs: 15,
            catchup_session_ttl_secs: 45,
            provider_affinity_ttl_secs: shared::defaults::default_provider_affinity_ttl_secs(),
            hls_wrap_media_playlist: true,
            throttle_str: None,
            throttle_kbps: 0,
            shared_burst_buffer_mb: 12,
            shared_burst_secs: shared::defaults::default_shared_burst_secs(),
            shared_subscriber_idle_timeout_secs: 300,
            cleanup_queue_capacity: 4096,
            recent_eviction_reentry_ttl: Duration::from_millis(DEFAULT_RECENT_EVICTION_REENTRY_TTL_MS),
            admission_strategies: None,
        }
    }
}
impl From<&StreamConfigDto> for StreamConfig {
    fn from(dto: &StreamConfigDto) -> Self {
        Self {
            retry: dto.retry,
            metrics_enabled: dto.metrics_enabled,
            buffer: dto.buffer.as_ref().map(Into::into),
            grace_period_millis: dto.grace_period_millis,
            grace_period_timeout_secs: dto.grace_period_timeout_secs,
            grace_period_hold_stream: dto.grace_period_hold_stream,
            hls_session_ttl_secs: dto.hls_session_ttl_secs,
            catchup_session_ttl_secs: dto.catchup_session_ttl_secs,
            provider_affinity_ttl_secs: dto.provider_affinity_ttl_secs,
            hls_wrap_media_playlist: dto.hls_wrap_media_playlist,
            throttle_str: dto.throttle.clone(),
            throttle_kbps: dto.throttle.as_ref().map_or(0u64, |throttle| parse_to_kbps(throttle).unwrap_or(0u64)),
            shared_burst_buffer_mb: dto.shared_burst_buffer_mb,
            shared_burst_secs: dto.shared_burst_secs,
            shared_subscriber_idle_timeout_secs: dto.shared_subscriber_idle_timeout_secs,
            cleanup_queue_capacity: dto.cleanup_queue_capacity,
            recent_eviction_reentry_ttl: Duration::from_millis(dto.recent_eviction_reentry_ttl_ms),
            admission_strategies: dto.admission_strategies.clone(),
        }
    }
}

impl From<&StreamConfig> for StreamConfigDto {
    fn from(instance: &StreamConfig) -> Self {
        Self {
            retry: instance.retry,
            metrics_enabled: instance.metrics_enabled,
            buffer: instance.buffer.as_ref().map(Into::into),
            grace_period_millis: instance.grace_period_millis,
            grace_period_timeout_secs: instance.grace_period_timeout_secs,
            grace_period_hold_stream: instance.grace_period_hold_stream,
            hls_session_ttl_secs: instance.hls_session_ttl_secs,
            catchup_session_ttl_secs: instance.catchup_session_ttl_secs,
            provider_affinity_ttl_secs: instance.provider_affinity_ttl_secs,
            hls_wrap_media_playlist: instance.hls_wrap_media_playlist,
            throttle: instance.throttle_str.clone(),
            throttle_kbps: instance.throttle_kbps,
            shared_burst_buffer_mb: instance.shared_burst_buffer_mb,
            shared_burst_secs: instance.shared_burst_secs,
            shared_subscriber_idle_timeout_secs: instance.shared_subscriber_idle_timeout_secs,
            cleanup_queue_capacity: instance.cleanup_queue_capacity,
            recent_eviction_reentry_ttl_ms: instance
                .recent_eviction_reentry_ttl
                .as_millis()
                .try_into()
                .unwrap_or(DEFAULT_RECENT_EVICTION_REENTRY_TTL_MS),
            admission_strategies: instance.admission_strategies.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CustomStreamResponse {
    pub channel_unavailable: Option<TransportStreamBuffer>,
    pub user_connections_exhausted: Option<TransportStreamBuffer>, // user has no more connections
    pub provider_connections_exhausted: Option<TransportStreamBuffer>, // provider limit reached, has no more connections
    pub low_priority_preempted: Option<TransportStreamBuffer>,         // stream was preempted by a higher-priority user
    pub user_account_expired: Option<TransportStreamBuffer>,
    pub panel_api_provisioning: Option<TransportStreamBuffer>,
    pub hls_session_or_lease_expired: Option<TransportStreamBuffer>,
    pub maintenance: Option<TransportStreamBuffer>, // input taken out of service by an operator
    pub panel_api_provisioning_hls_segments: Vec<TransportStreamBuffer>,
}

#[cfg(test)]
mod tests {
    use super::{StreamBufferConfig, StreamConfig};
    use shared::model::{AdmissionStrategy, ClusterFlags, PlaylistItemType, StreamBufferConfigDto, StreamConfigDto};

    #[test]
    fn stream_config_defaults_reentry_ttl_to_the_shared_default() {
        let config = StreamConfig::default();
        assert_eq!(
            config.recent_eviction_reentry_ttl,
            std::time::Duration::from_millis(shared::defaults::DEFAULT_RECENT_EVICTION_REENTRY_TTL_MS)
        );
        // The documented default is 3000 ms for backward compatibility.
        assert_eq!(shared::defaults::DEFAULT_RECENT_EVICTION_REENTRY_TTL_MS, 3000);
        assert_eq!(shared::defaults::default_recent_eviction_reentry_ttl_ms(), 3000);
    }

    #[test]
    fn stream_config_preserves_missing_admission_strategies() {
        let domain = StreamConfig::from(&StreamConfigDto::default());
        assert_eq!(domain.admission_strategies, None);
    }

    #[test]
    fn stream_config_preserves_explicit_empty_admission_strategies() {
        let domain =
            StreamConfig::from(&StreamConfigDto { admission_strategies: Some(vec![]), ..StreamConfigDto::default() });
        assert_eq!(domain.admission_strategies, Some(vec![]));
    }

    #[test]
    fn stream_config_roundtrips_admission_strategies() {
        let domain = StreamConfig {
            retry: true,
            metrics_enabled: true,
            buffer: None,
            grace_period_millis: 2_000,
            grace_period_timeout_secs: 10,
            grace_period_hold_stream: true,
            hls_session_ttl_secs: 5,
            catchup_session_ttl_secs: 5,
            provider_affinity_ttl_secs: 30,
            hls_wrap_media_playlist: false,
            throttle_str: None,
            throttle_kbps: 0,
            shared_burst_buffer_mb: 1,
            shared_burst_secs: 3,
            shared_subscriber_idle_timeout_secs: 300,
            cleanup_queue_capacity: 4096,
            recent_eviction_reentry_ttl: std::time::Duration::from_millis(2_500),
            admission_strategies: Some(vec![
                AdmissionStrategy::EvictUserOldest,
                AdmissionStrategy::GraceHoldStream,
                AdmissionStrategy::EvictUserLatest,
            ]),
        };

        let dto = StreamConfigDto::from(&domain);
        assert_eq!(dto.recent_eviction_reentry_ttl_ms, 2_500);
        assert_eq!(dto.shared_burst_secs, 3);
        assert_eq!(StreamConfig::from(&dto).shared_burst_secs, 3);
        assert_eq!(dto.provider_affinity_ttl_secs, 30);
        assert_eq!(StreamConfig::from(&dto).provider_affinity_ttl_secs, 30);
        assert!(!dto.hls_wrap_media_playlist);
        assert!(!StreamConfig::from(&dto).hls_wrap_media_playlist);
        assert_eq!(
            dto.admission_strategies,
            Some(vec![
                AdmissionStrategy::EvictUserOldest,
                AdmissionStrategy::GraceHoldStream,
                AdmissionStrategy::EvictUserLatest,
            ])
        );
    }

    #[test]
    fn buffer_without_clusters_roundtrips_as_all_clusters() {
        let dto = StreamBufferConfigDto { enabled: true, size: 2048, clusters: None, ..Default::default() };
        let domain = StreamBufferConfig::from(&dto);
        assert_eq!(domain.clusters, None);
        assert!(domain.is_enabled_for(PlaylistItemType::Live));
        assert!(domain.is_enabled_for(PlaylistItemType::Video));
        assert!(domain.is_enabled_for(PlaylistItemType::Series));
        assert!(domain.is_enabled_for(PlaylistItemType::Catchup));
        assert_eq!(StreamBufferConfigDto::from(&domain).clusters, None);
    }

    #[test]
    fn buffer_live_only_roundtrips_and_skips_vod_series_and_catchup() {
        let dto = StreamBufferConfigDto {
            enabled: true,
            size: 2048,
            clusters: Some(ClusterFlags::Live),
            ..Default::default()
        };
        let domain = StreamBufferConfig::from(&dto);
        assert_eq!(domain.clusters, Some(ClusterFlags::Live));
        assert!(domain.is_enabled_for(PlaylistItemType::Live));
        assert!(!domain.is_enabled_for(PlaylistItemType::Video));
        assert!(!domain.is_enabled_for(PlaylistItemType::Series));
        assert!(!domain.is_enabled_for(PlaylistItemType::Catchup));
        assert_eq!(StreamBufferConfigDto::from(&domain).clusters, Some(ClusterFlags::Live));
    }

    #[test]
    fn buffer_vod_only_includes_catchup() {
        let domain =
            StreamBufferConfig { enabled: true, size: 2048, max_bytes_mb: 5, clusters: Some(ClusterFlags::Vod) };
        assert!(!domain.is_enabled_for(PlaylistItemType::Live));
        assert!(domain.is_enabled_for(PlaylistItemType::Video));
        assert!(domain.is_enabled_for(PlaylistItemType::Catchup));
        assert!(!domain.is_enabled_for(PlaylistItemType::Series));
    }
}
