use crate::{
    defaults::{
        default_resource_retry_attempts, default_resource_retry_backoff_ms, default_resource_retry_backoff_multiplier,
        is_default_resource_retry_attempts, is_default_resource_retry_backoff_ms,
        is_default_resource_retry_backoff_multiplier, is_empty_optional_vec, is_false,
    },
    error::TuliproxError,
    model::{
        CacheConfigDto, GeoIpConfigDto, HlsCacheConfigDto, HlsOriginTelemetryConfigDto, QosAggregationConfigDto,
        RateLimitConfigDto, StreamConfigDto, StreamHistoryConfigDto,
    },
    utils::hex_to_u8_16,
};
use log::warn;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ReverseProxyDisabledHeaderConfigDto {
    #[serde(default, skip_serializing_if = "is_false")]
    pub referer_header: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub x_header: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cloudflare_header: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_header: Vec<String>,
}

impl ReverseProxyDisabledHeaderConfigDto {
    pub fn is_empty(&self) -> bool {
        !self.referer_header
            && !self.x_header
            && !self.cloudflare_header
            && self.custom_header.iter().all(|h| h.trim().is_empty())
    }

    pub fn clean(&mut self) { self.custom_header.retain(|h| !h.trim().is_empty()); }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ReverseProxyConfigDto {
    #[serde(default, skip_serializing_if = "is_false")]
    pub resource_rewrite_disabled: bool,
    pub rewrite_secret: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_retry: Option<ResourceRetryConfigDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_header: Option<ReverseProxyDisabledHeaderConfigDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<StreamConfigDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<CacheConfigDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<RateLimitConfigDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geoip: Option<GeoIpConfigDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_history: Option<StreamHistoryConfigDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qos_aggregation: Option<QosAggregationConfigDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hls_cache: Option<HlsCacheConfigDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hls_origin_telemetry: Option<HlsOriginTelemetryConfigDto>,
    #[serde(default, skip_serializing_if = "is_empty_optional_vec")]
    pub trusted_proxies: Option<Vec<String>>,
}

impl ReverseProxyConfigDto {
    pub fn is_empty(&self) -> bool {
        !self.resource_rewrite_disabled
            && self.disabled_header.as_ref().is_none_or(ReverseProxyDisabledHeaderConfigDto::is_empty)
            && self.resource_retry.as_ref().is_none_or(ResourceRetryConfigDto::is_default)
            && (self.stream.is_none() || self.stream.as_ref().is_some_and(super::stream::StreamConfigDto::is_empty))
            && (self.cache.is_none() || self.cache.as_ref().is_some_and(super::cache::CacheConfigDto::is_empty))
            && (self.rate_limit.is_none()
                || self.rate_limit.as_ref().is_some_and(super::rate_limit::RateLimitConfigDto::is_empty))
            && (self.geoip.is_none() || self.geoip.as_ref().is_some_and(super::geoip::GeoIpConfigDto::is_empty))
            && (self.stream_history.is_none()
                || self.stream_history.as_ref().is_some_and(super::stream_history::StreamHistoryConfigDto::is_empty))
            && (self.qos_aggregation.is_none()
                || self.qos_aggregation.as_ref().is_some_and(QosAggregationConfigDto::is_empty))
            && (self.hls_cache.is_none() || self.hls_cache.as_ref().is_some_and(HlsCacheConfigDto::is_empty))
            && self.hls_origin_telemetry.as_ref().is_none_or(HlsOriginTelemetryConfigDto::is_empty)
            && self.trusted_proxies.as_ref().is_none_or(|list| list.iter().all(|entry| entry.trim().is_empty()))
    }

    pub fn redact_secrets(&mut self) { super::redact_secret_value(&mut self.rewrite_secret); }

    pub fn restore_redacted_secrets(&mut self, current: &Self) {
        super::restore_redacted_secret_value(&mut self.rewrite_secret, &current.rewrite_secret);
    }

    pub fn clean(&mut self) {
        if let Some(disabled) = self.disabled_header.as_mut() {
            disabled.clean();
            if disabled.is_empty() {
                self.disabled_header = None;
            }
        }
        if self.resource_retry.as_ref().is_some_and(ResourceRetryConfigDto::is_default) {
            self.resource_retry = None;
        }
        if self.stream.as_ref().is_some_and(StreamConfigDto::is_empty) {
            self.stream = None;
        }
        if self.cache.as_ref().is_some_and(CacheConfigDto::is_empty) {
            self.cache = None;
        }
        if self.rate_limit.as_ref().is_some_and(RateLimitConfigDto::is_empty) {
            self.rate_limit = None;
        }
        if self.geoip.as_ref().is_some_and(GeoIpConfigDto::is_empty) {
            self.geoip = None;
        }
        if self.stream_history.as_ref().is_some_and(StreamHistoryConfigDto::is_empty) {
            self.stream_history = None;
        }
        if self.qos_aggregation.as_ref().is_some_and(QosAggregationConfigDto::is_empty) {
            self.qos_aggregation = None;
        }
        if let Some(hls_cache) = self.hls_cache.as_mut() {
            hls_cache.clean();
            if hls_cache.is_empty() {
                self.hls_cache = None;
            }
        }
        if self.hls_origin_telemetry.as_ref().is_some_and(HlsOriginTelemetryConfigDto::is_empty) {
            self.hls_origin_telemetry = None;
        }
        if let Some(proxies) = self.trusted_proxies.as_mut() {
            proxies.retain(|entry| !entry.trim().is_empty());
            if proxies.is_empty() {
                self.trusted_proxies = None;
            }
        }
    }

    pub(crate) fn prepare(&mut self, storage_dir: &str) -> Result<(), TuliproxError> {
        self.rewrite_secret = self.rewrite_secret.trim().to_string();
        if !self.resource_rewrite_disabled {
            if self.rewrite_secret.is_empty() {
                return Err(TuliproxError::ConfigReverseProxy(
                    "rewrite_secret is required when resource rewrite is enabled".to_string(),
                ));
            }
            // A client copy of the config holds the mask; saving restores or rejects it.
            if self.rewrite_secret != super::REDACTED_SECRET {
                hex_to_u8_16(&self.rewrite_secret).map_err(TuliproxError::ConfigReverseProxy)?;
            }
        }

        if let Some(stream) = self.stream.as_mut() {
            stream.prepare()?;
        }
        if let Some(cache) = self.cache.as_mut() {
            if cache.enabled && self.resource_rewrite_disabled {
                warn!("The cache is disabled because resource rewrite is disabled");
                cache.enabled = false;
            }
            cache.prepare(storage_dir)?;
        }

        if let Some(rate_limit) = self.rate_limit.as_mut() {
            if rate_limit.enabled {
                rate_limit.prepare()?;
            }
        }

        let mut stream_history_enabled = false;
        if let Some(stream_history) = self.stream_history.as_mut() {
            stream_history.prepare(storage_dir)?;
            stream_history_enabled = stream_history.stream_history_enabled;
        }
        if let Some(qos_aggregation) = self.qos_aggregation.as_mut() {
            qos_aggregation.prepare(stream_history_enabled)?;
        }

        if let Some(resource_retry) = self.resource_retry.as_mut() {
            resource_retry.prepare()?;
        }
        if let Some(hls_cache) = self.hls_cache.as_mut() {
            hls_cache.prepare()?;
        }
        if let Some(hls_origin_telemetry) = self.hls_origin_telemetry.as_ref() {
            hls_origin_telemetry.prepare()?;
        }

        if let Some(proxies) = self.trusted_proxies.as_mut() {
            let mut seen = std::collections::HashSet::new();
            let mut deduped = Vec::new();
            // Replace the list only after every entry checked out, so a
            // failed entry leaves the list as written.
            for raw in proxies.iter() {
                let entry = raw.trim();
                if entry.is_empty() {
                    continue;
                }
                let canonical = canonical_trusted_proxy(entry).ok_or_else(|| {
                    TuliproxError::ConfigReverseProxy(format!(
                        "Invalid reverse_proxy.trusted_proxies entry '{entry}', expected CIDR or IP address"
                    ))
                })?;
                if seen.insert(canonical.clone()) {
                    deduped.push(canonical);
                }
            }
            *proxies = deduped;
        }
        if self.trusted_proxies.as_ref().is_some_and(Vec::is_empty) {
            self.trusted_proxies = None;
        }

        Ok(())
    }
}

/// Canonical CIDR form of one trusted-proxy entry: a CIDR stays a CIDR, a plain address becomes a host route.
pub fn canonical_trusted_proxy(entry: &str) -> Option<String> {
    if entry.contains('/') {
        let network = crate::model::canonical_cidr(entry)?;
        // Addresses are compared as IPv4 when they are IPv4-mapped, so such a network has to be one too.
        let (ip, prefix) = network.split_once('/')?;
        let mapped = ip.parse::<std::net::Ipv6Addr>().ok().and_then(|ip| ip.to_ipv4_mapped());
        let prefix = prefix.parse::<u8>().ok()?.checked_sub(96);
        Some(mapped.zip(prefix).map_or_else(|| network.clone(), |(ip, prefix)| format!("{ip}/{prefix}")))
    } else {
        let ip = entry.parse::<std::net::IpAddr>().ok()?.to_canonical();
        let prefix = if ip.is_ipv4() { 32 } else { 128 };
        Some(format!("{ip}/{prefix}"))
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ResourceRetryConfigDto {
    #[serde(default = "default_resource_retry_attempts", skip_serializing_if = "is_default_resource_retry_attempts")]
    pub max_attempts: u32,
    #[serde(
        default = "default_resource_retry_backoff_ms",
        skip_serializing_if = "is_default_resource_retry_backoff_ms"
    )]
    pub backoff_millis: u64,
    #[serde(
        default = "default_resource_retry_backoff_multiplier",
        skip_serializing_if = "is_default_resource_retry_backoff_multiplier"
    )]
    pub backoff_multiplier: f64,
    #[serde(default, skip_serializing_if = "is_empty_optional_vec")]
    pub failover_redirect_patterns: Option<Vec<String>>,
}

impl Default for ResourceRetryConfigDto {
    fn default() -> Self {
        Self {
            max_attempts: default_resource_retry_attempts(),
            backoff_millis: default_resource_retry_backoff_ms(),
            backoff_multiplier: default_resource_retry_backoff_multiplier(),
            failover_redirect_patterns: None,
        }
    }
}

impl ResourceRetryConfigDto {
    /// True when every field matches its documented default and the user has not
    /// written an explicit (even if empty) `failover_redirect_patterns` section.
    /// `Some(vec![])` is preserved on purpose — writing `failover_redirect_patterns: []`
    /// signals "I have a retry block, just no patterns" and dropping it would lose intent.
    pub fn is_default(&self) -> bool {
        self.max_attempts == default_resource_retry_attempts()
            && self.backoff_millis == default_resource_retry_backoff_ms()
            && (self.backoff_multiplier - default_resource_retry_backoff_multiplier()).abs() < f64::EPSILON
            && self.failover_redirect_patterns.is_none()
    }

    pub fn prepare(&mut self) -> Result<(), TuliproxError> {
        if let Some(failover_redirect_patterns) = self.failover_redirect_patterns.as_mut() {
            for pattern in failover_redirect_patterns {
                if let Err(err) = crate::model::REGEX_CACHE.get_or_compile(pattern) {
                    return Err(TuliproxError::RegexCompile(format!("{pattern} {err}")));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::model::{
        ByteSize, HlsCacheConfigDto, HlsSegmentRepairConfigDto, HlsSegmentRepairMode, QosAggregationConfigDto,
        ReverseProxyConfigDto, StreamHistoryConfigDto,
    };

    #[test]
    fn prepare_accepts_the_masked_rewrite_secret_with_rewrite_enabled() {
        let mut dto =
            ReverseProxyConfigDto { rewrite_secret: crate::model::REDACTED_SECRET.to_string(), ..Default::default() };

        assert_eq!(dto.prepare("/tmp").map_err(|err| err.to_string()), Ok(()));
        assert_eq!(dto.rewrite_secret, crate::model::REDACTED_SECRET);
    }

    #[test]
    fn serializing_stream_history_under_reverse_proxy_uses_nested_yaml_shape() {
        let cfg = ReverseProxyConfigDto {
            rewrite_secret: "00112233445566778899aabbccddeeff".to_string(),
            stream_history: Some(StreamHistoryConfigDto {
                stream_history_enabled: true,
                stream_history_batch_size: 64,
                stream_history_retention_days: 14,
                stream_history_directory: "/var/lib/tuliprox/history".to_string(),
                ..Default::default()
            }),
            qos_aggregation: None,
            ..Default::default()
        };

        let serialized = serde_saphyr::to_string(&cfg).expect("serialization should succeed");
        assert!(serialized.contains("stream_history:"), "expected nested stream_history block, got: {serialized}");
    }

    #[test]
    fn prepare_uses_default_directory_when_stream_history_directory_is_blank() {
        let mut cfg = ReverseProxyConfigDto {
            rewrite_secret: "00112233445566778899aabbccddeeff".to_string(),
            stream_history: Some(StreamHistoryConfigDto {
                stream_history_enabled: true,
                stream_history_batch_size: 64,
                stream_history_retention_days: 14,
                stream_history_directory: String::new(),
                ..Default::default()
            }),
            ..Default::default()
        };

        cfg.prepare("storage").expect("prepare should succeed with blank directory");
        let sh = cfg.stream_history.as_ref().unwrap();
        // Blank directory must resolve to an absolute path ending with the default subdir name.
        assert!(
            sh.stream_history_directory.ends_with("stream_history"),
            "expected default subdir 'stream_history', got: {}",
            sh.stream_history_directory
        );
        assert!(
            std::path::Path::new(&sh.stream_history_directory).is_absolute(),
            "expected absolute path, got: {}",
            sh.stream_history_directory
        );
    }

    #[test]
    fn prepare_normalizes_relative_stream_history_directory_against_storage_dir() {
        use std::path::{Path, PathBuf};

        let storage_dir = if cfg!(windows) { r"C:\data\tuliprox" } else { "/var/lib/tuliprox" };
        let mut cfg = ReverseProxyConfigDto {
            rewrite_secret: "00112233445566778899aabbccddeeff".to_string(),
            stream_history: Some(StreamHistoryConfigDto {
                stream_history_enabled: true,
                stream_history_batch_size: 64,
                stream_history_retention_days: 14,
                stream_history_directory: "history".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };

        cfg.prepare(storage_dir).expect("prepare should succeed");

        let stream_history = cfg.stream_history.expect("stream history should exist");
        let expected = PathBuf::from(storage_dir).join("history");
        let actual = Path::new(&stream_history.stream_history_directory);
        assert_eq!(actual.file_name(), expected.file_name());
        assert!(actual.ends_with("history"), "directory should end with 'history', got: {actual:?}");
    }

    #[test]
    fn qos_aggregation_deserializes_under_reverse_proxy() {
        let yaml = r"
rewrite_secret: 00112233445566778899aabbccddeeff
stream_history:
  stream_history_enabled: true
qos_aggregation:
  enabled: true
  interval_secs: 300
";

        let cfg: ReverseProxyConfigDto = serde_saphyr::from_str(yaml).expect("reverse_proxy should deserialize");
        let qos = cfg.qos_aggregation.expect("qos_aggregation should deserialize");
        assert!(qos.enabled);
        assert_eq!(qos.interval_secs, 300);
    }

    #[test]
    fn prepare_disables_qos_aggregation_when_stream_history_is_disabled() {
        let mut cfg = ReverseProxyConfigDto {
            rewrite_secret: "00112233445566778899aabbccddeeff".to_string(),
            qos_aggregation: Some(QosAggregationConfigDto { enabled: true, interval_secs: 300, ..Default::default() }),
            ..Default::default()
        };

        cfg.prepare("storage").expect("prepare should succeed");
        let qos = cfg.qos_aggregation.expect("qos_aggregation should remain present");
        assert!(!qos.enabled, "qos_aggregation must disable itself when stream_history is disabled");
    }

    #[test]
    fn prepare_rejects_zero_qos_aggregation_interval_when_enabled() {
        let mut cfg = ReverseProxyConfigDto {
            rewrite_secret: "00112233445566778899aabbccddeeff".to_string(),
            stream_history: Some(StreamHistoryConfigDto { stream_history_enabled: true, ..Default::default() }),
            qos_aggregation: Some(QosAggregationConfigDto { enabled: true, interval_secs: 0, ..Default::default() }),
            ..Default::default()
        };

        let err = cfg.prepare("storage").expect_err("prepare must reject zero interval");
        assert!(err.to_string().contains("interval_secs"), "unexpected error: {err}");
    }

    #[test]
    fn reverse_proxy_prepare_rejects_invalid_hls_cache_byte_size() {
        let mut cfg = ReverseProxyConfigDto {
            rewrite_secret: "00112233445566778899aabbccddeeff".to_string(),
            hls_cache: Some(HlsCacheConfigDto { cache_bytes: ByteSize::new("10XB"), ..Default::default() }),
            ..Default::default()
        };

        let err = cfg.prepare("storage").expect_err("invalid hls cache byte size must be rejected");

        assert!(err.to_string().contains("Invalid size"), "unexpected error: {err}");
    }

    #[test]
    fn reverse_proxy_clean_removes_default_hls_cache() {
        let mut cfg = ReverseProxyConfigDto {
            rewrite_secret: "00112233445566778899aabbccddeeff".to_string(),
            hls_cache: Some(HlsCacheConfigDto::default()),
            ..Default::default()
        };

        cfg.clean();

        assert!(cfg.hls_cache.is_none());
    }

    #[test]
    fn reverse_proxy_clean_keeps_non_default_hls_segment_repair() {
        let mut cfg = ReverseProxyConfigDto {
            rewrite_secret: "00112233445566778899aabbccddeeff".to_string(),
            hls_cache: Some(HlsCacheConfigDto {
                segment_repair: HlsSegmentRepairConfigDto {
                    max_level: HlsSegmentRepairMode::Medium,
                    apply_to_first_segments: 1,
                    max_parallel_repairs: 1,
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };

        cfg.clean();

        let Some(hls_cache) = cfg.hls_cache else {
            panic!("non-default hls segment repair must keep hls_cache");
        };
        assert_eq!(hls_cache.segment_repair.max_level, HlsSegmentRepairMode::Medium);
        assert_eq!(hls_cache.segment_repair.apply_to_first_segments, 1);
        assert_eq!(hls_cache.segment_repair.max_parallel_repairs, 1);
    }

    #[test]
    fn trusted_proxies_parse_plain_addresses_and_cidrs() {
        let yaml = r"
rewrite_secret: 00112233445566778899aabbccddeeff
trusted_proxies:
  - 10.0.0.2
  - 172.18.0.0/16
  - 2001:db8::1
  - fd00::/8
";
        let mut cfg: ReverseProxyConfigDto = serde_saphyr::from_str(yaml).expect("trusted_proxies should deserialize");
        cfg.prepare("storage").expect("prepare should accept the entries");
        assert_eq!(
            cfg.trusted_proxies,
            Some(vec![
                "10.0.0.2/32".to_string(),
                "172.18.0.0/16".to_string(),
                "2001:db8::1/128".to_string(),
                "fd00::/8".to_string(),
            ])
        );
        assert!(!cfg.is_empty());
    }

    #[test]
    fn trusted_proxies_prepare_drops_empty_entries_and_duplicates() {
        let mut cfg = ReverseProxyConfigDto {
            rewrite_secret: "00112233445566778899aabbccddeeff".to_string(),
            trusted_proxies: Some(vec![
                " 10.0.0.2 ".to_string(),
                String::new(),
                "10.0.0.2/32".to_string(),
                "172.18.0.9/16".to_string(),
            ]),
            ..Default::default()
        };

        cfg.prepare("storage").expect("prepare should succeed");
        assert_eq!(cfg.trusted_proxies, Some(vec!["10.0.0.2/32".to_string(), "172.18.0.0/16".to_string()]));
    }

    #[test]
    fn trusted_proxies_with_mapped_addresses_become_ipv4_networks() {
        let canonical = |entry| super::canonical_trusted_proxy(entry).expect("a network");
        assert_eq!(canonical("::ffff:10.0.0.0/104"), "10.0.0.0/8");
        assert_eq!(canonical("::ffff:10.0.0.2/128"), "10.0.0.2/32");
        assert_eq!(canonical("::ffff:10.0.0.2"), "10.0.0.2/32");
        assert_eq!(canonical("fd00::1/8"), "fd00::/8");
        assert_eq!(canonical("::/0"), "::/0");
    }

    #[test]
    fn trusted_proxies_prepare_rejects_a_wrong_entry_and_names_it() {
        let mut cfg = ReverseProxyConfigDto {
            rewrite_secret: "00112233445566778899aabbccddeeff".to_string(),
            trusted_proxies: Some(vec!["10.0.0.2".to_string(), "not-an-address".to_string()]),
            ..Default::default()
        };

        let err = cfg.prepare("storage").expect_err("prepare must reject the wrong entry");
        assert!(err.to_string().contains("not-an-address"), "error must name the entry: {err}");
        assert!(err.to_string().contains("trusted_proxies"), "error must name the setting: {err}");
    }

    #[test]
    fn trusted_proxies_only_empty_entries_count_as_empty_and_clean_to_none() {
        let mut cfg = ReverseProxyConfigDto {
            rewrite_secret: "00112233445566778899aabbccddeeff".to_string(),
            trusted_proxies: Some(vec![String::new(), "  ".to_string()]),
            ..Default::default()
        };
        assert!(cfg.is_empty());

        cfg.prepare("storage").expect("prepare should succeed");
        assert_eq!(cfg.trusted_proxies, None);
        assert!(cfg.is_empty());
    }

    #[test]
    fn trusted_proxies_round_trip_through_save_and_clean() {
        let mut cfg = ReverseProxyConfigDto {
            rewrite_secret: "00112233445566778899aabbccddeeff".to_string(),
            trusted_proxies: Some(vec!["10.0.0.2/32".to_string(), "fd00::/8".to_string()]),
            ..Default::default()
        };
        cfg.clean();
        assert_eq!(cfg.trusted_proxies, Some(vec!["10.0.0.2/32".to_string(), "fd00::/8".to_string()]));

        let yaml = serde_saphyr::to_string(&cfg).expect("serialization should succeed");
        assert!(yaml.contains("trusted_proxies:"), "expected trusted_proxies block, got: {yaml}");
        let restored: ReverseProxyConfigDto = serde_saphyr::from_str(&yaml).expect("round trip should parse");
        assert_eq!(restored.trusted_proxies, cfg.trusted_proxies);
    }

    #[test]
    fn trusted_proxies_prepare_failure_keeps_the_list_as_written() {
        let mut cfg = ReverseProxyConfigDto {
            rewrite_secret: "00112233445566778899aabbccddeeff".to_string(),
            trusted_proxies: Some(vec!["${env:TP_NEW}".to_string(), "10.0.0.2/32".to_string()]),
            ..Default::default()
        };

        let err = cfg.prepare("storage").expect_err("a reference entry is not a CIDR");
        assert!(err.to_string().contains("${env:TP_NEW}"), "error must name the entry: {err}");
        assert_eq!(
            cfg.trusted_proxies,
            Some(vec!["${env:TP_NEW}".to_string(), "10.0.0.2/32".to_string()]),
            "a failed prepare must not empty the list"
        );
    }
}
