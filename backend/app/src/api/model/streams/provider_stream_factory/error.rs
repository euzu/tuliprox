use super::ProviderStreamFactoryOptions;
use crate::{
    api::model::StreamError,
    utils::content_coding::{content_decoding_error_from_io, ContentCodingError},
};
use reqwest::{header::HeaderMap, StatusCode};
use shared::{
    model::{ConnectFailureReason, PlaylistItemType},
    utils::Internable,
};
use std::{error::Error as StdError, io};
use tuliprox_session::{response_headers::ProviderResponseHeaderError, stream_ctx::ProviderStreamCtx};
use url::Url;

pub(super) fn record_provider_open_failure(
    ctx: &ProviderStreamCtx,
    stream_options: &ProviderStreamFactoryOptions,
    reason: ConnectFailureReason,
    provider_http_status: Option<StatusCode>,
    provider_error_class: Option<&str>,
) {
    let Some(failure_stage) = stream_options.get_connect_failure_stage() else { return };
    let provider_name =
        stream_options.get_provider().map_or_else(|| "unknown".intern(), |provider| provider.name.clone());
    let Some(info) = stream_options.build_connect_failed_stream_info(provider_name) else { return };
    // Resolve target_name from target_id using the stable target config name.
    let target_name = ctx.app_config.get_target_by_id(info.channel.target_id).as_deref().map(|t| (&t.name).intern());
    ctx.connection_manager.record_connect_failed_with_provider_failure(
        &info,
        reason,
        failure_stage,
        provider_http_status.map(|status| status.as_u16()),
        provider_error_class,
        target_name,
    );
}

pub(super) fn classify_provider_status_error(status: StatusCode) -> &'static str {
    if status.is_client_error() {
        "http_4xx"
    } else if status.is_server_error() {
        "http_5xx"
    } else if status.is_redirection() {
        "http_3xx"
    } else {
        "http_other"
    }
}

fn provider_content_type_looks_like_html(headers: &HeaderMap) -> bool {
    headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case("text/html"))
}

/// Providers may mislabel media as `text/html`; `206` or `Content-Range` indicate a real ranged payload.
pub(super) fn should_reject_success_response_content_type(
    item_type: PlaylistItemType,
    status: StatusCode,
    headers: &HeaderMap,
) -> bool {
    !item_type.is_live_adaptive()
        && status != StatusCode::PARTIAL_CONTENT
        && !headers.contains_key(reqwest::header::CONTENT_RANGE)
        && provider_content_type_looks_like_html(headers)
}

#[derive(Debug)]
pub(super) enum ProviderStreamRequestFailure {
    HlsStatus {
        status: StatusCode,
        headers: Vec<(String, String)>,
    },
    Status {
        status: StatusCode,
        provider_error_class: &'static str,
        serve_channel_unavailable: bool,
        /// The status the provider itself answered with, when the failure is a provider refusal rather than a local one.
        upstream_status: Option<StatusCode>,
    },
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ProviderStreamPreparationError {
    #[error(transparent)]
    ContentCoding(#[from] ContentCodingError),

    #[error(transparent)]
    ResponseHeader(#[from] ProviderResponseHeaderError),

    #[error("provider response head is unavailable for status {status} or Content-Range={has_content_range}")]
    DeferredResponseHead { status: StatusCode, has_content_range: bool },
}

impl ProviderStreamPreparationError {
    pub(super) fn provider_error_class(&self) -> &'static str {
        match self {
            Self::ContentCoding(ContentCodingError::InvalidHeader | ContentCodingError::Unsupported(_))
            | Self::ResponseHeader(ProviderResponseHeaderError::InvalidContentEncoding) => "content_encoding",
            Self::ContentCoding(ContentCodingError::EncodedPartialContent) => "encoded_partial_content",
            Self::ContentCoding(ContentCodingError::PrefixRead(_)) => "body",
            Self::ResponseHeader(
                ProviderResponseHeaderError::InvalidContentLength | ProviderResponseHeaderError::InvalidContentRange,
            )
            | Self::DeferredResponseHead { .. } => "response_headers",
        }
    }
}

impl ProviderStreamRequestFailure {
    pub(super) fn status(&self) -> StatusCode {
        match self {
            Self::Status { status, .. } | Self::HlsStatus { status, .. } => *status,
        }
    }

    /// Only a stream open that the provider refused with 401, 403 or 429 cools the account down.
    /// HLS resource failures and server-side errors shared by the whole pool do not.
    pub(super) fn starts_account_cooldown(&self) -> bool {
        match self {
            Self::Status { upstream_status: Some(status), .. } => {
                matches!(*status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS)
            }
            Self::Status { upstream_status: None, .. } | Self::HlsStatus { .. } => false,
        }
    }

    pub(super) fn provider_error_class(&self) -> &'static str {
        match self {
            Self::Status { provider_error_class, .. } => provider_error_class,
            Self::HlsStatus { status, .. } => classify_provider_status_error(*status),
        }
    }

    pub(super) fn should_serve_channel_unavailable(&self) -> bool {
        match self {
            Self::Status { serve_channel_unavailable, .. } => *serve_channel_unavailable,
            Self::HlsStatus { .. } => false,
        }
    }
}

pub(super) fn classify_provider_io_error(err: &std::io::Error) -> &'static str {
    use std::io::ErrorKind;

    match err.kind() {
        ErrorKind::TimedOut => "timeout",
        ErrorKind::ConnectionRefused
        | ErrorKind::ConnectionReset
        | ErrorKind::ConnectionAborted
        | ErrorKind::NotConnected => "connect",
        ErrorKind::AddrNotAvailable => "dns",
        _ => {
            let lowered = err.to_string().to_ascii_lowercase();
            if lowered.contains("dns")
                || lowered.contains("failed to lookup address information")
                || lowered.contains("name or service not known")
                || lowered.contains("no such host")
                || lowered.contains("temporary failure in name resolution")
            {
                "dns"
            } else {
                "io"
            }
        }
    }
}

pub(super) fn provider_decoded_body_error(error: &io::Error) -> StreamError {
    if let Some(error) = content_decoding_error_from_io(error) {
        return StreamError::ContentDecoding(format!("coding={}", error.coding.as_http_token()));
    }

    let mut source = StdError::source(error);
    while let Some(current) = source {
        if let Some(error) = current.downcast_ref::<reqwest::Error>() {
            return StreamError::reqwest(error);
        }
        source = current.source();
    }
    StreamError::StdIo(error.to_string())
}

pub(super) fn failed_stream_account(
    input: &crate::model::ConfigInput,
    options: &ProviderStreamFactoryOptions,
) -> Option<crate::model::ConfigInput> {
    let url = &options.url;
    let matches = |username: Option<&str>, password: Option<&str>| {
        crate::model::url_carries_account_credentials(url.as_str(), username, password)
    };
    let matches_origin = |base: &str| {
        input
            .resolve_url(base)
            .ok()
            .and_then(|base| Url::parse(&base).ok())
            .is_some_and(|base| base.origin() == url.origin())
    };
    let account = if let Some(allocated) = &options.account {
        if input.name == allocated.name {
            input.clone()
        } else {
            let alias = input.aliases.iter().flatten().find(|alias| alias.name == allocated.name)?;
            input.as_input(alias)
        }
    } else if matches(input.username.as_deref(), input.password.as_deref()) && matches_origin(&input.url) {
        input.clone()
    } else {
        let alias = input.aliases.iter().flatten().find(|alias| {
            matches(alias.username.as_deref(), alias.password.as_deref()) && matches_origin(&alias.url)
        })?;
        input.as_input(alias)
    };
    if options.account.as_ref().is_some_and(|allocated| account.account_identity() != allocated.account_identity()) {
        return None;
    }
    Some(account)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status_failure(status: StatusCode, upstream_status: Option<StatusCode>) -> ProviderStreamRequestFailure {
        ProviderStreamRequestFailure::Status {
            status,
            provider_error_class: "test",
            serve_channel_unavailable: false,
            upstream_status,
        }
    }

    #[test]
    fn only_401_403_429_open_failures_start_a_cooldown() {
        for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN, StatusCode::TOO_MANY_REQUESTS] {
            assert!(
                status_failure(status, Some(status)).starts_account_cooldown(),
                "{status} must cool the account down"
            );
        }
        for status in [StatusCode::BAD_GATEWAY, StatusCode::INTERNAL_SERVER_ERROR, StatusCode::NOT_FOUND] {
            assert!(
                !status_failure(status, Some(status)).starts_account_cooldown(),
                "{status} is shared by the whole pool and must not cool the account down"
            );
        }
        assert!(!status_failure(StatusCode::SERVICE_UNAVAILABLE, None).starts_account_cooldown());
    }

    #[test]
    fn hls_resource_failures_never_start_a_cooldown() {
        for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN, StatusCode::TOO_MANY_REQUESTS] {
            let failure = ProviderStreamRequestFailure::HlsStatus { status, headers: Vec::new() };
            assert!(!failure.starts_account_cooldown(), "an HLS resource fetch must not cool the account down");
        }
    }

    #[test]
    fn transport_error_status_mapping_starts_a_cooldown() {
        use crate::utils::request::request_failed_status;

        // A plain stream gets no HTTP response; the status only survives in the transport message.
        for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN, StatusCode::TOO_MANY_REQUESTS] {
            let message = format!("Request failed ({status}): http://provider.example/live/1.ts");
            assert_eq!(request_failed_status(&message), Some(status));
            let failure = status_failure(StatusCode::SERVICE_UNAVAILABLE, request_failed_status(&message));
            assert!(failure.starts_account_cooldown(), "a transport {status} must cool the account down");
        }
        let message = "Request failed (502 Bad Gateway): http://provider.example/live/1.ts";
        let failure = status_failure(StatusCode::SERVICE_UNAVAILABLE, request_failed_status(message));
        assert!(!failure.starts_account_cooldown(), "a transport 502 must not cool the account down");
    }
}
