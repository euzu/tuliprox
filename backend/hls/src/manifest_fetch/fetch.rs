use super::{
    error::{is_hls_retryable_initial_manifest_fetch_error, HlsManifestRejectLogReason, OriginManifestFetchError},
    http::{
        fetch_hls_origin_manifest_recovery_direct_target, fetch_origin_manifest_once, hls_manifest_redirect_host,
        origin_manifest_fetch_error_from_io_error, resolved_hls_manifest_request_url_from_input,
        response_to_fetched_manifest, same_origin, ManifestRecoveryAttemptLogContext,
    },
    model::{FetchedOriginManifest, HlsOriginManifestFetchContext, RetryPolicy, DEFAULT_HLS_TARGET_DURATION_SECS},
    selection_log::{log_manifest_initial_attempt, log_manifest_retry_scheduled, ManifestRetryLogKind},
    telemetry::observe_manifest_attempt,
};
#[cfg(any(test, feature = "test-support"))]
use super::{model::LiveHlsOriginEntry, selection_log::log_origin_refresh_retry_scheduled};
use crate::{
    append_hls_provider_session_headers,
    availability::{
        record_retryable_manifest_attempt_failure, ManifestRetryUrgency, HLS_FAST_MANIFEST_RETRY_MAX_DELAY_MS,
    },
    headers::merge_hls_provider_session_headers,
    manifest_origin_binding::HlsManifestOriginBinding,
    observability::hls_origin_log_value,
    scrub_hls_origin_headers, MAX_MANUAL_REDIRECTS,
};
use axum::http::HeaderMap;
use futures::FutureExt;
use log::debug;
#[cfg(any(test, feature = "test-support"))]
use reqwest::Client;
use std::time::Duration;
use tokio::time::timeout;
#[cfg(any(test, feature = "test-support"))]
use tuliprox_core::utils::content_coding::ContentCodingError;
use tuliprox_core::utils::{
    content_coding::OutboundContentCodingPolicy,
    request::{
        send_input_with_retry_and_provider_policy_with_manual_redirects_and_options_result,
        send_input_with_retry_and_provider_policy_with_options_result, RequestFetchOptions,
    },
};
use tuliprox_parser::hls::{classify_hls_playlist, rewrite_hls_url, HlsPlaylistKind};
use url::Url;

enum HlsOriginManifestFetchMode<'a> {
    InitialGlobalPolicy,
    RecoveryDirectTarget {
        binding: &'a HlsManifestOriginBinding,
        reason: Option<&'a HlsManifestRejectLogReason>,
        log_context: ManifestRecoveryAttemptLogContext,
    },
}

pub struct HlsOriginManifestFetchRequest<'a> {
    context: &'a HlsOriginManifestFetchContext,
    mode: HlsOriginManifestFetchMode<'a>,
}

impl<'a> HlsOriginManifestFetchRequest<'a> {
    pub const fn initial_global_policy(context: &'a HlsOriginManifestFetchContext) -> Self {
        Self { context, mode: HlsOriginManifestFetchMode::InitialGlobalPolicy }
    }

    pub(super) const fn recovery_direct_target(
        context: &'a HlsOriginManifestFetchContext,
        binding: &'a HlsManifestOriginBinding,
        reason: Option<&'a HlsManifestRejectLogReason>,
        log_context: ManifestRecoveryAttemptLogContext,
    ) -> Self {
        Self { context, mode: HlsOriginManifestFetchMode::RecoveryDirectTarget { binding, reason, log_context } }
    }

    /// Both pre-dispatch gates: the origin binding is still current and the shared
    /// attempt is open. The fetch repeats this gate immediately before dispatch.
    pub(super) async fn ensure_dispatch_allowed(&self) -> Result<(), OriginManifestFetchError> {
        self.context.ensure_dispatch_allowed().await
    }
}

/// Fetches an origin manifest in the requested mode; a pinned recovery may fall back to the profile mirrors.
pub async fn fetch_hls_origin_manifest_request(
    request: HlsOriginManifestFetchRequest<'_>,
) -> Result<FetchedOriginManifest, OriginManifestFetchError> {
    request.ensure_dispatch_allowed().await?;
    let result = match request.mode {
        HlsOriginManifestFetchMode::InitialGlobalPolicy => {
            fetch_hls_origin_manifest_initial_global_policy(request.context).await
        }
        HlsOriginManifestFetchMode::RecoveryDirectTarget { binding, reason, log_context } => {
            match fetch_hls_origin_manifest_recovery_direct_target(request.context, binding, reason, log_context).await
            {
                Ok(fetched) => resolve_single_variant_master_manifest(request.context, fetched).await,
                Err(error)
                    if recovery_profile_failover_allowed(
                        &request.context.origin_entry,
                        &error,
                        request.context.attempt.as_deref(),
                    ) =>
                {
                    // The recovery owner already began this logical attempt. Try one
                    // bounded URL-profile cycle without resetting its shared budget.
                    fetch_hls_origin_manifest_global_policy(request.context, 1, true).await
                }
                Err(error) => Err(error),
            }
        }
    };
    match result {
        Ok(fetched) => Ok(fetched),
        Err(error) => Err(request.context.classify_current_error(error).await),
    }
}

/// Initial fetch with the full global retry budget.
async fn fetch_hls_origin_manifest_initial_global_policy(
    context: &HlsOriginManifestFetchContext,
) -> Result<FetchedOriginManifest, OriginManifestFetchError> {
    fetch_hls_origin_manifest_global_policy(context, context.retry_policy.attempt_count(), false).await
}

/// Returns `true` when a failed pinned recovery fetch may retry through the
/// other URLs of the entry's `provider://` profile.
///
/// Requires the opt-in flag, a profile with more than one URL, and a failure
/// class that triggers URL failover.
pub(super) fn recovery_profile_failover_allowed(
    entry: &super::model::LiveHlsOriginEntry,
    error: &OriginManifestFetchError,
    attempt: Option<&super::model::HlsManifestAttemptContext>,
) -> bool {
    let supported_failure = match error {
        OriginManifestFetchError::RetryableStatus(status, _)
            if *status == axum::http::StatusCode::PROXY_AUTHENTICATION_REQUIRED =>
        {
            attempt.is_none_or(super::model::HlsManifestAttemptContext::permits_407_retry)
        }
        OriginManifestFetchError::PermanentStatus(status) | OriginManifestFetchError::RetryableStatus(status, _) => {
            tuliprox_core::utils::request::should_trigger_failover(*status)
        }
        OriginManifestFetchError::Request(_)
        | OriginManifestFetchError::Redirect(_)
        | OriginManifestFetchError::Timeout => true,
        _ => false,
    };
    entry.profile_recovery_failover()
        && entry.url().scheme() == "provider"
        && entry.url_failover_provider().is_some_and(|profile| profile.urls.len() > 1)
        && supported_failure
}

#[allow(clippy::too_many_lines, reason = "One loop owns the shared attempt budget and its original failure.")]
/// Fetches the origin manifest with the global URL-failover policy across
/// `attempts` attempts.
///
/// `reuse_recovery_attempt` skips the initial-attempt log when a recovery owner
/// already started this logical attempt.
async fn fetch_hls_origin_manifest_global_policy(
    context: &HlsOriginManifestFetchContext,
    attempts: usize,
    reuse_recovery_attempt: bool,
) -> Result<FetchedOriginManifest, OriginManifestFetchError> {
    if !reuse_recovery_attempt {
        log_manifest_initial_attempt(context).await;
    }
    let input_source = context.origin_entry.to_input_source();
    let (account_binding, progress_generation) = {
        let session = context.session.read().await;
        let account_binding = if session.origin_account_binding.is_some() { "present" } else { "absent" };
        (account_binding, session.origin_control.progress_generation)
    };
    debug!(
        "HLS origin manifest request started: account_binding={account_binding} request_url={}",
        hls_origin_log_value(input_source.url.as_str())
    );
    let fetch_options = RequestFetchOptions::with_attempt_idle_timeout(Duration::from_millis(
        context.origin_manifest_timeout_ms.max(1),
    ))
    .with_content_coding(OutboundContentCodingPolicy::Identity)
    .with_proxy_authentication_failover(context.attempt.as_ref().is_none_or(|attempt| attempt.permits_407_retry()))
    .without_resource_retries();

    // This HLS loop owns the logical manifest-attempt budget. Each iteration may traverse one bounded provider URL
    // failover cycle and redirect chain, but the generic resource-retry counter is not nested beneath it.
    for attempt_index in 0..attempts {
        context.ensure_current_origin().await?;
        let shared_index = context.attempt.as_ref().map_or(attempt_index, |attempt| {
            if reuse_recovery_attempt {
                attempt.logical_attempts().saturating_sub(1)
            } else {
                attempt.logical_attempts()
            }
        });
        if !reuse_recovery_attempt && context.attempt.as_ref().is_some_and(|attempt| !attempt.begin_logical_attempt()) {
            return Err(OriginManifestFetchError::RetryExhausted);
        }
        let input_ref = &input_source;
        let fetch_result = observe_manifest_attempt(context, shared_index, |timing| async move {
            let response_result = if context.use_manual_redirects {
                send_input_with_retry_and_provider_policy_with_manual_redirects_and_options_result(
                    &context.app_config,
                    &context.no_redirect_client,
                    input_ref,
                    Some(&context.headers),
                    context.origin_entry.url(),
                    MAX_MANUAL_REDIRECTS,
                    fetch_options,
                )
                .await
            } else {
                send_input_with_retry_and_provider_policy_with_options_result(
                    &context.app_config,
                    &context.client,
                    input_ref,
                    Some(&context.headers),
                    context.origin_entry.url(),
                    fetch_options,
                )
                .await
            };
            match response_result {
                Ok(response_result) => {
                    let provider_url_index = response_result.provider_url_index;
                    let resolved_request_url = resolved_hls_manifest_request_url_from_input(
                        input_ref,
                        provider_url_index,
                        context.origin_entry.url(),
                    );
                    response_to_fetched_manifest(
                        response_result.response,
                        provider_url_index,
                        resolved_request_url,
                        context.origin_manifest_timeout_ms,
                        timing,
                    )
                    .await
                }
                Err(err) => Err(origin_manifest_fetch_error_from_io_error(&err)),
            }
        })
        .await;
        context.ensure_current_origin().await?;
        let fetch_result = match fetch_result {
            Ok(fetched) => resolve_single_variant_master_manifest(context, fetched).await,
            Err(err) => Err(err),
        };
        let fetch_result = match fetch_result {
            Ok(fetched) => Ok(fetched),
            Err(error) => Err(context.classify_current_error(error).await),
        };
        match fetch_result {
            Ok(fetched) => return Ok(fetched.with_attempts(attempt_index + 1)),
            Err(err) if is_hls_retryable_initial_manifest_fetch_error(&err) && shared_index + 1 < attempts => {
                let retry_after_ms = match &err {
                    OriginManifestFetchError::RetryableStatus(_, Some(retry_after_ms)) => {
                        let session = context.session.read().await;
                        Some(cap_manifest_retry_after_ms(&session, *retry_after_ms))
                    }
                    _ => None,
                };
                let jitter_ms = if retry_after_ms.is_some() { 0 } else { context.retry_policy.sample_jitter_ms() };
                let delay_ms = next_retry_delay_ms(&context.retry_policy, shared_index, retry_after_ms, jitter_ms);
                let first_fast_retry = shared_index == 0
                    && delay_ms <= HLS_FAST_MANIFEST_RETRY_MAX_DELAY_MS
                    && matches!(&err, OriginManifestFetchError::RetryableStatus(status, _) if status.is_server_error());
                let urgency =
                    if first_fast_retry { ManifestRetryUrgency::FirstFastRetry } else { ManifestRetryUrgency::Normal };
                record_retryable_manifest_attempt_failure(
                    context,
                    progress_generation,
                    &err,
                    current_time_millis(),
                    urgency,
                )
                .await;
                log_manifest_retry_scheduled(
                    context,
                    ManifestRetryLogKind::InitialFetch,
                    shared_index,
                    attempts,
                    delay_ms,
                    None,
                    Some(&err),
                )
                .await;
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
            }
            Err(err) => return Err(err),
        }
    }
    Err(OriginManifestFetchError::RetryExhausted)
}

/// The shared cache timeline only consumes media playlists, but a live or bounded archive origin
/// may answer with a master that wraps exactly one variant. Follow that variant so its media
/// playlist feeds the timeline. Media playlists and masters with several variants or separate
/// renditions are returned unchanged.
async fn resolve_single_variant_master_manifest(
    context: &HlsOriginManifestFetchContext,
    master: FetchedOriginManifest,
) -> Result<FetchedOriginManifest, OriginManifestFetchError> {
    if classify_hls_playlist(&master.body) != HlsPlaylistKind::Master {
        return Ok(master);
    }
    let (Ok(master_url), Some(variant_url)) =
        (Url::parse(&master.final_manifest_url), single_variant_url(&master.body, &master.final_manifest_url))
    else {
        return Ok(master);
    };
    let entry_request_url = Url::parse(&master.resolved_request_url).ok();
    let headers = master_variant_request_headers(
        &context.headers,
        entry_request_url.as_ref(),
        &master_url,
        &master.provider_session_headers,
        &variant_url,
    );
    let mut variant = observe_manifest_attempt(context, 0, |timing| {
        timeout(
            Duration::from_millis(context.origin_manifest_timeout_ms.max(1)),
            fetch_origin_manifest_once(
                &variant_url,
                &headers,
                &context.client,
                &context.no_redirect_client,
                context.use_manual_redirects,
                master.provider_url_index,
                context.origin_manifest_timeout_ms,
                timing,
            ),
        )
        .map(|result| result.unwrap_or_else(|_| Err(OriginManifestFetchError::Timeout)))
    })
    .await?;
    if classify_hls_playlist(&variant.body) != HlsPlaylistKind::Media {
        return Err(OriginManifestFetchError::Request(
            "single-variant master variant is not a media playlist".to_string(),
        ));
    }
    debug!(
        "HLS single-variant master resolved to its variant: master_url={} variant_url={}",
        hls_origin_log_value(&master.final_manifest_url),
        hls_origin_log_value(&variant.final_manifest_url)
    );
    let variant_final_url = Url::parse(&variant.final_manifest_url).ok();
    if variant_final_url.as_ref().is_some_and(|url| same_origin(&master_url, url)) {
        variant.provider_session_headers =
            merge_hls_provider_session_headers(&master.provider_session_headers, &variant.provider_session_headers);
    }
    // Recovery stays bound to the entry request, which re-resolves the master with the headers
    // the entry fetch already used, instead of replaying them against the variant's origin.
    variant.redirect_host = entry_request_url
        .as_ref()
        .zip(variant_final_url.as_ref())
        .and_then(|(request_url, final_url)| hls_manifest_redirect_host(request_url, final_url));
    variant.resolved_request_url = master.resolved_request_url;
    variant.attempts = master.attempts;
    variant.candidate_requests = master.candidate_requests;
    variant.selection = master.selection;
    Ok(variant)
}

/// Configured outbound headers only travel to the origin the entry request already targeted, and
/// master session cookies only to the master's own origin; anything else is scrubbed like a
/// cross-origin redirect.
pub(super) fn master_variant_request_headers(
    source_headers: &HeaderMap,
    entry_request_url: Option<&Url>,
    master_url: &Url,
    master_session_headers: &HeaderMap,
    variant_url: &Url,
) -> HeaderMap {
    let mut headers = source_headers.clone();
    if !entry_request_url.is_some_and(|url| same_origin(url, variant_url)) {
        scrub_hls_origin_headers(&mut headers, None);
    }
    if same_origin(master_url, variant_url) {
        append_hls_provider_session_headers(&mut headers, master_session_headers);
    }
    headers
}

/// URL of the only `#EXT-X-STREAM-INF` variant. `None` when the master lists several variants or
/// external renditions (`#EXT-X-MEDIA` with `URI`), since choosing one would drop audio or quality.
pub(super) fn single_variant_url(body: &str, master_url: &str) -> Option<Url> {
    let mut variant_pending = false;
    let mut variant = None;
    for line in body.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if line.starts_with("#EXT-X-STREAM-INF:") {
            variant_pending = true;
        } else if line.starts_with("#EXT-X-MEDIA:") && line.contains("URI=") {
            return None;
        } else if variant_pending && !line.starts_with('#') {
            if variant.replace(line).is_some() {
                return None;
            }
            variant_pending = false;
        }
    }
    let url = Url::parse(&rewrite_hls_url(master_url, variant?)?).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

pub(super) fn cap_manifest_retry_after_ms(session: &crate::HlsSession, retry_after_ms: u64) -> u64 {
    let target_duration_ms = session
        .origin_control
        .target_duration_snapshot_ms
        .filter(|duration_ms| *duration_ms > 0)
        .or_else(|| session.target_duration.filter(|seconds| *seconds > 0).map(|seconds| u64::from(seconds) * 1_000))
        .unwrap_or(u64::from(DEFAULT_HLS_TARGET_DURATION_SECS) * 1_000);
    retry_after_ms.min(target_duration_ms / 2)
}

pub(super) fn next_retry_delay_ms(
    retry_policy: &RetryPolicy,
    attempt_index: usize,
    retry_after_ms: Option<u64>,
    jitter_ms: u64,
) -> u64 {
    retry_after_ms
        .unwrap_or_else(|| retry_policy.delay_for_attempt_ms(attempt_index + 1, jitter_ms).unwrap_or_default())
}

pub(super) use tuliprox_core::utils::current_time_millis;

/// Fetches the live entry manifest with the retry policy's delays and per-attempt timeout.
#[cfg(any(test, feature = "test-support"))]
pub(super) async fn refresh_from_live_hls_entrypoint_with_retries(
    origin_entry: &LiveHlsOriginEntry,
    headers: &HeaderMap,
    client: &Client,
    no_redirect_client: &Client,
    use_manual_redirects: bool,
    origin_manifest_timeout_ms: u64,
    retry_policy: &RetryPolicy,
) -> Result<FetchedOriginManifest, OriginManifestFetchError> {
    let mut retry_after_delay_ms = None;
    let attempts = retry_policy.attempt_count();

    for attempt_index in 0..attempts {
        let delay_ms = retry_after_delay_ms.take().unwrap_or_else(|| {
            retry_policy.delay_for_attempt_ms(attempt_index, retry_policy.sample_jitter_ms()).unwrap_or_default()
        });
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }

        let fetch_result = timeout(
            Duration::from_millis(origin_manifest_timeout_ms.max(1)),
            fetch_origin_manifest_once(
                origin_entry.url(),
                headers,
                client,
                no_redirect_client,
                use_manual_redirects,
                None,
                origin_manifest_timeout_ms,
                None,
            ),
        )
        .await
        .map_err(|_| OriginManifestFetchError::Timeout);

        match fetch_result {
            Ok(Ok(fetched)) => return Ok(fetched.with_attempts(attempt_index + 1)),
            Ok(Err(OriginManifestFetchError::PermanentStatus(status))) => {
                return Err(OriginManifestFetchError::PermanentStatus(status));
            }
            Ok(Err(OriginManifestFetchError::NonRetryableStatus(status))) => {
                return Err(OriginManifestFetchError::NonRetryableStatus(status));
            }
            Ok(Err(OriginManifestFetchError::RetryableStatus(status, retry_after_ms))) => {
                if attempt_index + 1 == attempts {
                    return Err(OriginManifestFetchError::RetryableStatus(status, retry_after_ms));
                }
                log_origin_refresh_retry_scheduled(
                    origin_entry,
                    attempt_index,
                    next_retry_delay_ms(retry_policy, attempt_index, retry_after_ms, 0),
                    format!("status={}", status.as_u16()),
                );
                retry_after_delay_ms = retry_after_ms;
            }
            Ok(Err(OriginManifestFetchError::Request(err))) => {
                if attempt_index + 1 == attempts {
                    return Err(OriginManifestFetchError::Request(err));
                }
                log_origin_refresh_retry_scheduled(
                    origin_entry,
                    attempt_index,
                    next_retry_delay_ms(retry_policy, attempt_index, None, 0),
                    "error=request",
                );
            }
            Ok(Err(
                err @ (OriginManifestFetchError::ContentDecoding { .. }
                | OriginManifestFetchError::ContentCoding(ContentCodingError::PrefixRead(_))
                | OriginManifestFetchError::Redirect(_)
                | OriginManifestFetchError::Timeout),
            )) => {
                if attempt_index + 1 == attempts {
                    return Err(err);
                }
                log_origin_refresh_retry_scheduled(
                    origin_entry,
                    attempt_index,
                    next_retry_delay_ms(retry_policy, attempt_index, None, 0),
                    format!("error={}", err.log_label()),
                );
            }
            Err(OriginManifestFetchError::Timeout) => {
                if attempt_index + 1 == attempts {
                    return Err(OriginManifestFetchError::Timeout);
                }
                log_origin_refresh_retry_scheduled(
                    origin_entry,
                    attempt_index,
                    next_retry_delay_ms(retry_policy, attempt_index, None, 0),
                    "error=timeout",
                );
            }
            Ok(Err(
                err @ (OriginManifestFetchError::RetryExhausted
                | OriginManifestFetchError::RecoveryUnavailable { .. }
                | OriginManifestFetchError::DeterministicTimelineConflict(_)
                | OriginManifestFetchError::ProviderUnavailable(_)
                | OriginManifestFetchError::ContentCoding(_)
                | OriginManifestFetchError::DecodedBodyLimitExceeded { .. }
                | OriginManifestFetchError::InvalidUtf8 { .. }
                | OriginManifestFetchError::LocalRepresentationLimit(_)
                | OriginManifestFetchError::MalformedTransientRepresentation
                | OriginManifestFetchError::CommitGenerationExhausted),
            ))
            | Err(err) => return Err(err),
        }
    }

    Err(OriginManifestFetchError::RetryExhausted)
}

#[cfg(test)]
mod playback_profile_recovery_tests {
    use super::*;
    use axum::http::StatusCode;
    use shared::model::{ConfigProviderDto, ProviderUrlSelectionPolicy};
    use std::sync::Arc;
    use tuliprox_core::model::ConfigProvider;

    /// Live entry on the two-mirror `cdn` profile.
    fn entry() -> super::super::model::LiveHlsOriginEntry {
        let profile = Arc::new(ConfigProvider::from(&ConfigProviderDto {
            name: "cdn".into(),
            urls: vec!["http://pl.example.com".into(), "http://eu.example.com".into()],
            provider_url_selection_policy: ProviderUrlSelectionPolicy::RestartFromFirst,
            dns: None,
        }));
        super::super::model::LiveHlsOriginEntry::parse_with_url_failover_provider(
            "provider://cdn/ChannelA/mono.m3u8?token=fixture%2Btoken",
            Some(profile),
        )
        .unwrap()
    }

    /// Mirror recovery is off by default and, when on, follows only the qualifying HTTP failures.
    #[test]
    fn playback_profile_recovery_is_opt_in_and_preserves_http_policy() {
        let entry = entry();
        assert!(!recovery_profile_failover_allowed(&entry, &OriginManifestFetchError::Timeout, None));
        let entry = entry.with_profile_recovery_failover(true);
        for status in [StatusCode::NOT_FOUND, StatusCode::GONE] {
            assert!(recovery_profile_failover_allowed(
                &entry,
                &OriginManifestFetchError::PermanentStatus(status),
                None
            ));
        }
        for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN, StatusCode::BAD_REQUEST] {
            assert!(!recovery_profile_failover_allowed(
                &entry,
                &OriginManifestFetchError::PermanentStatus(status),
                None
            ));
        }
        assert!(recovery_profile_failover_allowed(
            &entry,
            &OriginManifestFetchError::RetryableStatus(StatusCode::SERVICE_UNAVAILABLE, None),
            None
        ));
        assert!(!recovery_profile_failover_allowed(
            &entry,
            &OriginManifestFetchError::RetryableStatus(StatusCode::NOT_IMPLEMENTED, None),
            None
        ));
        assert!(!recovery_profile_failover_allowed(
            &entry,
            &OriginManifestFetchError::NonRetryableStatus(StatusCode::PROXY_AUTHENTICATION_REQUIRED),
            None
        ));
        let retryable_407 = OriginManifestFetchError::RetryableStatus(StatusCode::PROXY_AUTHENTICATION_REQUIRED, None);
        let permit_attempt = super::super::model::HlsManifestAttemptContext::new(
            crate::HlsManifestCommitRequirement::CommittedManifestAllowed,
            true,
            None,
        );
        let forbid_attempt = super::super::model::HlsManifestAttemptContext::new(
            crate::HlsManifestCommitRequirement::CommittedManifestAllowed,
            false,
            None,
        );
        assert!(recovery_profile_failover_allowed(&entry, &retryable_407, Some(&permit_attempt)));
        assert!(!recovery_profile_failover_allowed(&entry, &retryable_407, Some(&forbid_attempt)));
        assert!(recovery_profile_failover_allowed(
            &entry,
            &OriginManifestFetchError::Request("transport".into()),
            None
        ));
        assert!(recovery_profile_failover_allowed(&entry, &OriginManifestFetchError::Timeout, None));
        let concrete = super::super::model::LiveHlsOriginEntry::parse("http://pl.example.com/ChannelA/mono.m3u8")
            .unwrap()
            .with_profile_recovery_failover(true);
        assert!(!recovery_profile_failover_allowed(&concrete, &OriginManifestFetchError::Timeout, None));
    }
}
