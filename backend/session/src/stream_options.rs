//! The reverse-proxy stream settings, resolved once per request.
//!
//! Reads the configuration and nothing else; the streaming layer it configures
//! lives here.

use crate::streams::buffered_stream::MAX_BUFFER_BYTES;
use shared::model::{ClusterFlags, PlaylistItemType, XtreamCluster};
use tuliprox_core::model::AppConfig;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StreamResponseMode {
    #[default]
    Stream,
    HlsResource,
}

pub struct StreamOptions {
    pub stream_retry: bool,
    pub buffer_enabled: bool,
    pub buffer_size: usize,
    pub buffer_max_bytes: usize,
    /// Clusters the ring buffer applies to. `None` means all clusters.
    pub buffer_clusters: Option<ClusterFlags>,
    pub pipe_provider_stream: bool,
    /// Finite HLS objects retain their upstream errors instead of serving a TS fallback.
    pub response_mode: StreamResponseMode,
}

impl StreamOptions {
    /// Whether the ring buffer applies to an item type. Catch-up counts as VOD.
    pub fn buffer_enabled_for(&self, item_type: PlaylistItemType) -> bool {
        self.buffer_enabled_for_cluster(item_type.cluster())
    }

    /// Whether the ring buffer applies to a playback cluster. Callers pass the
    /// source item cluster when the resource item type only describes the
    /// transport, for example a movie served as an HLS resource.
    pub fn buffer_enabled_for_cluster(&self, cluster: XtreamCluster) -> bool {
        self.buffer_enabled && self.buffer_clusters.is_none_or(|clusters| clusters.has_xtream_cluster(cluster))
    }

    /// The ring buffer size for an item type, or `0` when the buffer skips its cluster.
    pub fn buffer_size_for(&self, item_type: PlaylistItemType) -> usize {
        self.buffer_size_for_cluster(item_type.cluster())
    }

    /// The ring buffer size for a playback cluster, or `0` when the buffer skips its cluster.
    pub fn buffer_size_for_cluster(&self, cluster: XtreamCluster) -> usize {
        if self.buffer_enabled_for_cluster(cluster) {
            self.buffer_size
        } else {
            0
        }
    }

    /// Whether a stream of this item type pipes directly when retry is off.
    pub fn pipe_provider_stream_for(&self, item_type: PlaylistItemType) -> bool {
        self.pipe_provider_stream_for_cluster(item_type.cluster())
    }

    /// Whether a stream of this playback cluster pipes directly when retry is off.
    pub fn pipe_provider_stream_for_cluster(&self, cluster: XtreamCluster) -> bool {
        !self.stream_retry && !self.buffer_enabled_for_cluster(cluster)
    }
}

/// Constructs a `StreamOptions` object based on the application's reverse proxy configuration.
///
/// This function retrieves streaming-related settings from the configuration:
/// - `stream_retry`: whether retrying the stream is enabled,
/// - `buffer_enabled`: whether stream buffering is enabled,
/// - `buffer_size`: the size of the stream buffer.
///
/// If the reverse proxy or stream settings are not defined, default values are used:
/// - retry: `true`
/// - buffering: `false`
/// - buffer size: `0`
///
/// Additionally, it computes `pipe_provider_stream` as `!stream_retry && !buffer_enabled`.
/// This means direct provider piping is enabled only when retry is disabled and buffering is disabled.
///
/// `response_mode` is explicit so finite HLS resources cannot silently fall back to a TS stream.
///
/// Returns a `StreamOptions` instance with the resolved configuration.
pub fn get_stream_options(app_config: &AppConfig, response_mode: StreamResponseMode) -> StreamOptions {
    let (stream_retry, buffer_enabled, buffer_size, buffer_max_bytes, buffer_clusters) =
        app_config.config.load().reverse_proxy.as_ref().and_then(|reverse_proxy| reverse_proxy.stream.as_ref()).map_or(
            (true, false, 0, MAX_BUFFER_BYTES, None),
            |stream| {
                let (buffer_enabled, buffer_size, buffer_max_bytes, buffer_clusters) =
                    stream.buffer.as_ref().map_or((false, 0, MAX_BUFFER_BYTES, None), |buffer| {
                        let max_bytes = usize::try_from(buffer.max_bytes_mb.saturating_mul(1024 * 1024))
                            .unwrap_or(MAX_BUFFER_BYTES);
                        (buffer.enabled, buffer.size, max_bytes, buffer.clusters)
                    });
                (stream.retry, buffer_enabled, buffer_size, buffer_max_bytes, buffer_clusters)
            },
        );
    let pipe_provider_stream = !stream_retry && !buffer_enabled;
    StreamOptions {
        stream_retry,
        buffer_enabled,
        buffer_size,
        buffer_max_bytes,
        buffer_clusters,
        pipe_provider_stream,
        response_mode,
    }
}

#[cfg(test)]
mod tests {
    use super::{StreamOptions, StreamResponseMode};
    use shared::model::{ClusterFlags, PlaylistItemType, XtreamCluster};

    fn options(retry: bool, clusters: Option<ClusterFlags>) -> StreamOptions {
        StreamOptions {
            stream_retry: retry,
            buffer_enabled: true,
            buffer_size: 2048,
            buffer_max_bytes: 5 * 1024 * 1024,
            buffer_clusters: clusters,
            pipe_provider_stream: false,
            response_mode: StreamResponseMode::Stream,
        }
    }

    #[test]
    fn without_clusters_every_item_type_buffers() {
        let options = options(true, None);
        for item_type in
            [PlaylistItemType::Live, PlaylistItemType::Video, PlaylistItemType::Series, PlaylistItemType::Catchup]
        {
            assert!(options.buffer_enabled_for(item_type), "{item_type:?}");
            assert_eq!(options.buffer_size_for(item_type), 2048, "{item_type:?}");
            assert!(!options.pipe_provider_stream_for(item_type), "{item_type:?}");
        }
    }

    #[test]
    fn live_only_buffers_live_and_pipes_vod_series_and_catchup_without_retry() {
        let options = options(false, Some(ClusterFlags::Live));
        assert!(options.buffer_enabled_for(PlaylistItemType::Live));
        assert_eq!(options.buffer_size_for(PlaylistItemType::Live), 2048);
        assert!(!options.pipe_provider_stream_for(PlaylistItemType::Live));

        for item_type in [PlaylistItemType::Video, PlaylistItemType::Series, PlaylistItemType::Catchup] {
            assert!(!options.buffer_enabled_for(item_type), "{item_type:?}");
            assert_eq!(options.buffer_size_for(item_type), 0, "{item_type:?}");
            assert!(options.pipe_provider_stream_for(item_type), "{item_type:?}");
        }
    }

    #[test]
    fn vod_only_buffers_video_and_catchup() {
        let options = options(true, Some(ClusterFlags::Vod));
        assert!(!options.buffer_enabled_for(PlaylistItemType::Live));
        assert_eq!(options.buffer_size_for(PlaylistItemType::Live), 0);
        assert!(options.buffer_enabled_for(PlaylistItemType::Video));
        assert_eq!(options.buffer_size_for(PlaylistItemType::Video), 2048);
        assert!(options.buffer_enabled_for(PlaylistItemType::Catchup));
        assert_eq!(options.buffer_size_for(PlaylistItemType::Catchup), 2048);
        assert!(!options.buffer_enabled_for(PlaylistItemType::Series));
        assert_eq!(options.buffer_size_for(PlaylistItemType::Series), 0);
    }

    #[test]
    fn channel_cluster_selects_buffer_independently_of_item_type() {
        let vod_only = options(false, Some(ClusterFlags::Vod));
        assert!(vod_only.buffer_enabled_for_cluster(XtreamCluster::Video));
        assert_eq!(vod_only.buffer_size_for_cluster(XtreamCluster::Video), 2048);
        assert!(!vod_only.pipe_provider_stream_for_cluster(XtreamCluster::Video));
        assert!(!vod_only.buffer_enabled_for_cluster(XtreamCluster::Live));
        assert_eq!(vod_only.buffer_size_for_cluster(XtreamCluster::Live), 0);
        assert!(vod_only.pipe_provider_stream_for_cluster(XtreamCluster::Live));
        assert!(!vod_only.buffer_enabled_for_cluster(XtreamCluster::Series));
    }

    #[test]
    fn empty_clusters_buffer_nothing_and_pipe_without_retry() {
        let options = options(false, Some(ClusterFlags::empty()));
        for item_type in
            [PlaylistItemType::Live, PlaylistItemType::Video, PlaylistItemType::Series, PlaylistItemType::Catchup]
        {
            assert!(!options.buffer_enabled_for(item_type), "{item_type:?}");
            assert_eq!(options.buffer_size_for(item_type), 0, "{item_type:?}");
            assert!(options.pipe_provider_stream_for(item_type), "{item_type:?}");
        }
    }
}
