use tokio_util::sync::CancellationToken;

pub struct CancelTokens {
    pub(crate) scheduler: CancellationToken,
    pub(crate) hdhomerun: CancellationToken,
    pub(crate) file_watch: CancellationToken,
    pub(crate) provider_dns: CancellationToken,
    pub(crate) metadata: CancellationToken,
    pub(crate) qos_aggregation: CancellationToken,
    pub(crate) recordings: CancellationToken,
    pub(crate) hls_cache: CancellationToken,
    /// Member key refresh of failover groups; lives across config reloads.
    pub(crate) failover_groups: CancellationToken,
    /// Scrobble worker and user-state flush debounce; lives across
    /// config reloads and cancels only at shutdown.
    pub(crate) subsonic: CancellationToken,
}
impl Default for CancelTokens {
    fn default() -> Self {
        Self {
            scheduler: CancellationToken::new(),
            hdhomerun: CancellationToken::new(),
            file_watch: CancellationToken::new(),
            provider_dns: CancellationToken::new(),
            metadata: CancellationToken::new(),
            qos_aggregation: CancellationToken::new(),
            recordings: CancellationToken::new(),
            hls_cache: CancellationToken::new(),
            failover_groups: CancellationToken::new(),
            subsonic: CancellationToken::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::CancelTokens;

    #[test]
    fn subsonic_token_survives_scheduler_cancellation() {
        let tokens = CancelTokens::default();
        let subsonic = tokens.subsonic.clone();
        tokens.scheduler.cancel();
        assert!(!subsonic.is_cancelled());
        subsonic.cancel();
        assert!(subsonic.is_cancelled());
    }
}
