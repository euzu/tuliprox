use super::{
    get_grace_period_millis, is_media_server_stream_ref_url, open_media_server_stream_for_input,
    re_resolve_stalker_url_singleflight, should_defer_provider_open_for_grace_hold, should_refresh_stalker_playback,
    split_provider_stream_open, stalker_stream_kind,
    streaming::{
        plugin_upstream_headers, resolve_request_url_for_logging, resolve_stream_user_agent_index,
        session_headers_belong_to_allocation,
    },
    CurrentSessionGuard, StreamOptions,
};
use crate::{
    api::{
        model::{
            open_provider_stream_with_lifecycle, AppState, BoxedProviderStream, CustomVideoStreamType,
            ProviderStreamCustomReason, ProviderStreamFactoryOptions, ProviderStreamFactoryParams,
            ProviderStreamOpenLifecycle, ProviderStreamState, StreamDetails,
        },
        panel_api::{can_provision_on_exhausted, create_panel_api_provisioning_stream_details},
    },
    auth::Fingerprint,
    model::{ConfigInput, GracePeriodOptions},
    utils::debug_if_enabled,
};
use axum::http::HeaderMap;
use log::{debug, error, log_enabled, warn};
use shared::{
    error::TuliproxError,
    model::{FailureStage, PlaylistItemType, StreamChannel, UserConnectionPermission, VirtualId},
    utils::sanitize_sensitive_info,
};
use std::{collections::HashMap, sync::Arc};
use tokio_util::sync::CancellationToken;
use tuliprox_session::{ManagedProviderHandle, ProviderSessionHeaders, SessionProviderHeaders, StreamingStrategy};
use url::Url;

pub(super) struct StreamOpenContext<'a> {
    pub(super) app_state: &'a Arc<AppState>,
    pub(super) stream_options: &'a StreamOptions,
    pub(super) stream_url: &'a str,
    pub(super) username: &'a str,
    pub(super) fingerprint: &'a Fingerprint,
    pub(super) req_headers: &'a HeaderMap,
    pub(super) input: &'a Arc<ConfigInput>,
    pub(super) stream_channel: &'a StreamChannel,
    pub(super) item_type: PlaylistItemType,
    pub(super) content_representation: crate::api::model::ProviderContentRepresentationMode,
    pub(super) share_stream: bool,
    pub(super) virtual_id: VirtualId,
    pub(super) session_owner: Option<&'a str>,
    pub(super) user_agent_stream_index: Option<u64>,
    pub(super) force_provider: Option<&'a Arc<str>>,
    pub(super) stream_url_owner: Option<&'a Arc<str>>,
    pub(super) is_reopen: bool,
    pub(super) grace_period_options: GracePeriodOptions,
    pub(super) provider_grace_active: bool,
    pub(super) grace_resolution_context: Option<crate::api::model::GraceResolutionContext>,
    pub(super) guard_provider_name: Option<Arc<str>>,
}

#[derive(Default)]
struct OpenedProviderStream {
    stream: Option<BoxedProviderStream>,
    stream_info: crate::api::model::ProviderStreamInfo,
    provider_session_headers: ProviderSessionHeaders,
    raw_response_headers: Option<Vec<(String, String)>>,
    reconnect_flag: Option<CancellationToken>,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch_streaming_strategy(
    app_state: &Arc<AppState>,
    stream_options: &StreamOptions,
    stream_url: &str,
    username: &str,
    fingerprint: &Fingerprint,
    req_headers: &HeaderMap,
    input: &Arc<ConfigInput>,
    stream_channel: &StreamChannel,
    item_type: PlaylistItemType,
    content_representation: crate::api::model::ProviderContentRepresentationMode,
    share_stream: bool,
    connection_permission: UserConnectionPermission,
    force_provider: Option<&Arc<str>>,
    stream_url_owner: Option<&Arc<str>>,
    virtual_id: VirtualId,
    is_reopen: bool,
    session_owner: Option<&str>,
    session_headers: Option<&HashMap<String, String>>,
    grace_hold_override: Option<bool>,
    grace_resolution_context: Option<crate::api::model::GraceResolutionContext>,
    current_session: Option<CurrentSessionGuard<'_>>,
    mut streaming_strategy: StreamingStrategy,
) -> Result<StreamDetails, TuliproxError> {
    // A capacity wait can outlive the session snapshot: revalidate the account binding and
    // read the cookies valid now, before any upstream request is sent.
    let current_session_headers;
    let session_headers = match current_session {
        Some(guard) => {
            match app_state
                .active_users
                .current_session_provider_headers(guard.username, guard.token, guard.identity, stream_url)
                .await
            {
                SessionProviderHeaders::NoSession => {
                    app_state
                        .connection_manager
                        .release_managed_provider_handle(streaming_strategy.provider_handle.take());
                    return Err(TuliproxError::Errors("playback session ended or switched provider account"));
                }
                SessionProviderHeaders::NoHeaders => current_session_headers = None,
                SessionProviderHeaders::Headers(headers) => current_session_headers = Some(headers),
            }
            current_session_headers.as_ref()
        }
        None => session_headers,
    };
    let user_agent_stream_index = resolve_stream_user_agent_index(
        app_state,
        input,
        streaming_strategy.provider_handle.is_some(),
        username,
        session_owner,
    )
    .await;
    let mut grace_period_options = app_state.get_grace_options();
    grace_period_options.period_millis = get_grace_period_millis(
        connection_permission,
        &streaming_strategy.provider_stream_state,
        grace_period_options.period_millis,
    );
    if let Some(hold) = grace_hold_override {
        grace_period_options.hold_stream = hold;
    }
    let provider_grace_active =
        matches!(streaming_strategy.provider_stream_state, ProviderStreamState::GracePeriod(_, _));

    let guard_provider_name = streaming_strategy
        .provider_handle
        .as_ref()
        .and_then(|managed| managed.handle())
        .and_then(|handle| handle.allocation.get_provider_name());

    let StreamingStrategy { provider_stream_state, provider_handle, input_headers } = streaming_strategy;
    match provider_stream_state {
        ProviderStreamState::Custom { response: provider_stream, reason } => Ok(resolve_custom_stream_details(
            app_state,
            stream_options,
            fingerprint,
            input,
            content_representation,
            virtual_id,
            user_agent_stream_index,
            grace_period_options,
            grace_resolution_context,
            guard_provider_name,
            session_headers,
            provider_handle,
            provider_stream,
            reason,
        )),
        ProviderStreamState::Available(_provider_name, request_url)
        | ProviderStreamState::GracePeriod(_provider_name, request_url) => {
            resolve_available_provider_stream(
                StreamOpenContext {
                    app_state,
                    stream_options,
                    stream_url,
                    username,
                    fingerprint,
                    req_headers,
                    input,
                    stream_channel,
                    item_type,
                    content_representation,
                    share_stream,
                    virtual_id,
                    session_owner,
                    user_agent_stream_index,
                    force_provider,
                    stream_url_owner,
                    is_reopen,
                    grace_period_options,
                    provider_grace_active,
                    grace_resolution_context,
                    guard_provider_name,
                },
                provider_handle,
                input_headers,
                session_headers,
                request_url,
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_custom_stream_details(
    app_state: &Arc<AppState>,
    stream_options: &StreamOptions,
    fingerprint: &Fingerprint,
    input: &Arc<ConfigInput>,
    content_representation: crate::api::model::ProviderContentRepresentationMode,
    virtual_id: VirtualId,
    user_agent_stream_index: Option<u64>,
    grace_period_options: GracePeriodOptions,
    grace_resolution_context: Option<crate::api::model::GraceResolutionContext>,
    guard_provider_name: Option<Arc<str>>,
    session_headers: Option<&HashMap<String, String>>,
    mut provider_handle: Option<ManagedProviderHandle>,
    provider_stream: tuliprox_session::ProviderStreamResponse,
    reason: ProviderStreamCustomReason,
) -> StreamDetails {
    if reason == ProviderStreamCustomReason::ProviderExhausted && can_provision_on_exhausted(app_state, input) {
        if let Some(managed) = provider_handle.take() {
            drop(managed);
        }
        debug_if_enabled!(
            "panel_api: provider connections exhausted; sending provisioning stream for input {}",
            sanitize_sensitive_info(&input.name)
        );
        let mut details = create_panel_api_provisioning_stream_details(
            app_state,
            input,
            guard_provider_name.or_else(|| Some(input.name.clone())),
            &grace_period_options,
            fingerprint.addr,
            virtual_id,
        );
        details.content_representation = content_representation;
        return details;
    }

    let (stream, stream_info) = provider_stream;
    // When allocation is exhausted or no connection was acquired, guard_provider_name is None.
    // Use input.name as fallback so the provider field is never empty.
    let provider_name = guard_provider_name.unwrap_or_else(|| input.name.clone());
    StreamDetails {
        shared_subscriber_id: None,
        stream,
        stream_info,
        provider_name: Some(provider_name),
        request_url: None,
        session_headers: session_headers.cloned(),
        provider_session_headers: ProviderSessionHeaders::default(),
        user_agent_stream_index,
        grace_period: grace_period_options,
        provider_grace_active: false,
        disable_provider_grace: false,
        reconnect_flag: None,
        provider_handle: provider_handle.take(),
        content_representation,
        grace_resolution_context,
        custom_reason: Some(reason),
        response_mode: stream_options.response_mode,
        session_registration: None,
        raw_response_headers: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_provider_stream_factory_options(
    ctx: &StreamOpenContext<'_>,
    url: &Url,
    input_headers: Option<&HashMap<String, String>>,
    session_headers: Option<&HashMap<String, String>>,
    default_user_agent: Option<&str>,
    disabled_headers: Option<&crate::model::ReverseProxyDisabledHeaderConfig>,
    plugin_headers: Option<&[(String, String)]>,
    require_public_destination: bool,
) -> Result<ProviderStreamFactoryOptions, TuliproxError> {
    let mut options = ProviderStreamFactoryOptions::new(&ProviderStreamFactoryParams {
        addr: ctx.fingerprint.addr,
        item_type: ctx.item_type,
        share_stream: ctx.share_stream,
        stream_options: ctx.stream_options,
        stream_url: url,
        req_headers: ctx.req_headers,
        input_headers,
        session_headers,
        disabled_headers,
        default_user_agent,
        username: Some(ctx.username),
        client_ip: Some(&ctx.fingerprint.client_ip),
        stream_channel: Some(ctx.stream_channel),
        connect_failure_stage: Some(FailureStage::ProviderOpen),
        content_representation: ctx.content_representation,
        plugin_headers,
    });
    if let Some(stream_index) = ctx.user_agent_stream_index {
        options.apply_user_agent_stream_index(stream_index);
    }
    let provider_config = ctx.input.get_resolve_provider(url.as_ref());
    options.set_provider(provider_config);
    let route = ctx.app_state.route_for_account_url(ctx.input, ctx.guard_provider_name.as_deref(), url.as_ref())?;
    options.apply_input_options(ctx.input, Some(Arc::new(route)));
    if require_public_destination {
        options.require_public_destination();
    }
    Ok(options)
}

async fn open_http_provider_stream(
    ctx: &StreamOpenContext<'_>,
    url: &Url,
    input_headers: Option<&HashMap<String, String>>,
    lifecycle: Option<ProviderStreamOpenLifecycle>,
    session_headers: Option<&HashMap<String, String>>,
    plugin_headers: Option<&[(String, String)]>,
    require_public_destination: bool,
) -> Result<OpenedProviderStream, TuliproxError> {
    let default_user_agent = ctx.app_state.app_config.config.load().default_user_agent.clone();
    let disabled_headers = ctx.app_state.get_disabled_headers();
    let options = build_provider_stream_factory_options(
        ctx,
        url,
        input_headers,
        session_headers,
        default_user_agent.as_deref(),
        disabled_headers.as_ref(),
        plugin_headers,
        require_public_destination,
    )?;
    let reconnect_flag = options.get_reconnect_flag_clone();
    let opened = open_provider_stream_with_lifecycle(
        &ctx.app_state.provider_stream_ctx(),
        &ctx.app_state.http_clients.default.load(),
        options,
        lifecycle,
    )
    .await;
    Ok(match opened {
        None => OpenedProviderStream { reconnect_flag: Some(reconnect_flag), ..OpenedProviderStream::default() },
        Some(open) => {
            let open = split_provider_stream_open(open);
            OpenedProviderStream {
                stream: open.stream,
                stream_info: open.info,
                provider_session_headers: open.provider_session_headers,
                raw_response_headers: open.raw_response_headers,
                reconnect_flag: Some(reconnect_flag),
            }
        }
    })
}

#[allow(clippy::too_many_arguments)]
async fn refresh_and_retry_stalker_stream(
    ctx: &StreamOpenContext<'_>,
    provider_handle: &mut Option<ManagedProviderHandle>,
    input_headers: Option<&HashMap<String, String>>,
    session_headers: Option<&HashMap<String, String>>,
    plugin_headers: Option<&[(String, String)]>,
    opened: &mut OpenedProviderStream,
    request_url: &mut Arc<str>,
) -> Result<(), TuliproxError> {
    let force_stalker_refresh = opened.stream_info.as_ref().is_some_and(|(_, status, _, _)| status.is_client_error());
    let kind = stalker_stream_kind(ctx.stream_channel.cluster, ctx.item_type);
    let resolve_result = re_resolve_stalker_url_singleflight(
        ctx.app_state,
        ctx.input,
        ctx.guard_provider_name.as_deref().unwrap_or(&ctx.input.name),
        ctx.stream_channel.provider_id,
        kind,
        force_stalker_refresh,
    )
    .await;
    match resolve_result {
        Ok(Some(refreshed_url)) => {
            if let Ok(url) = Url::parse(&refreshed_url) {
                let default_user_agent = ctx.app_state.app_config.config.load().default_user_agent.clone();
                let disabled_headers = ctx.app_state.get_disabled_headers();
                let options = build_provider_stream_factory_options(
                    ctx,
                    &url,
                    input_headers,
                    session_headers,
                    default_user_agent.as_deref(),
                    disabled_headers.as_ref(),
                    plugin_headers,
                    true,
                )?;
                if let Some(m) = provider_handle.as_mut() {
                    let _ = m.renew_opening_tokens();
                }
                let retry_reconnect_flag = options.get_reconnect_flag_clone();
                let retry_lifecycle = provider_handle.as_ref().and_then(ProviderStreamOpenLifecycle::from_managed);
                let retried = open_provider_stream_with_lifecycle(
                    &ctx.app_state.provider_stream_ctx(),
                    &ctx.app_state.http_clients.default.load(),
                    options,
                    retry_lifecycle,
                )
                .await;
                if let Some(open) = retried {
                    let open = split_provider_stream_open(open);
                    opened.stream = open.stream;
                    opened.stream_info = open.info;
                    opened.provider_session_headers = open.provider_session_headers;
                    opened.raw_response_headers = open.raw_response_headers;
                    opened.reconnect_flag = Some(retry_reconnect_flag);
                    *request_url = refreshed_url;
                } else {
                    // Keep the original stream/stream_info: the upstream response
                    // might still be serveable, and its status is needed for reporting.
                    debug!("Stalker re-resolve retry could not open a stream, keeping original provider response");
                }
            }
        }
        Ok(None) => {}
        Err(err) => {
            warn!("Failed to refresh Stalker playback URL: {}", sanitize_sensitive_info(&err.to_string()));
        }
    }
    Ok(())
}

async fn open_provider_stream_for_request(
    ctx: &StreamOpenContext<'_>,
    provider_handle: &mut Option<ManagedProviderHandle>,
    input_headers: Option<&HashMap<String, String>>,
    session_headers: Option<&HashMap<String, String>>,
    defer_provider_stream_until_grace_check: bool,
    request_url: &mut Arc<str>,
) -> Result<OpenedProviderStream, TuliproxError> {
    if defer_provider_stream_until_grace_check {
        debug_if_enabled!(
            "Deferring provider stream open until grace check completes for {}",
            sanitize_sensitive_info(resolve_request_url_for_logging(ctx.input, request_url.as_ref()).as_ref())
        );
        return Ok(OpenedProviderStream::default());
    }
    if is_media_server_stream_ref_url(request_url.as_ref()) {
        return Ok(
            match open_media_server_stream_for_input(ctx.app_state, ctx.input, request_url.as_ref(), ctx.req_headers)
                .await
            {
                Ok((stream, stream_info)) => {
                    OpenedProviderStream { stream: Some(stream), stream_info, ..OpenedProviderStream::default() }
                }
                Err(err) => {
                    error!("Can't open media-server stream: {err}");
                    OpenedProviderStream::default()
                }
            },
        );
    }

    let parsed_url = Url::parse(request_url);
    let request_url_valid = parsed_url.is_ok();
    let mut plugin_headers: Option<Vec<(String, String)>> = None;
    let mut opened = if let Ok(url) = parsed_url {
        plugin_headers = plugin_upstream_headers(
            ctx.app_state,
            ctx.stream_channel,
            ctx.virtual_id,
            &url,
            ctx.username,
            input_headers,
            session_headers,
        )
        .await;
        let lifecycle = provider_handle.as_ref().and_then(ProviderStreamOpenLifecycle::from_managed);
        open_http_provider_stream(
            ctx,
            &url,
            input_headers,
            lifecycle,
            session_headers,
            plugin_headers.as_deref(),
            ctx.input.input_type.is_stalker(),
        )
        .await?
    } else {
        OpenedProviderStream::default()
    };
    if should_refresh_stalker_playback(
        ctx.input.input_type,
        request_url_valid,
        opened.stream_info.as_ref().map(|(_, status, _, _)| *status),
    ) {
        refresh_and_retry_stalker_stream(
            ctx,
            provider_handle,
            input_headers,
            session_headers,
            plugin_headers.as_deref(),
            &mut opened,
            request_url,
        )
        .await?;
    }
    Ok(opened)
}

pub(super) async fn resolve_available_provider_stream(
    ctx: StreamOpenContext<'_>,
    mut provider_handle: Option<ManagedProviderHandle>,
    input_headers: Option<HashMap<String, String>>,
    session_headers: Option<&HashMap<String, String>>,
    mut request_url: Arc<str>,
) -> Result<StreamDetails, TuliproxError> {
    debug_if_enabled!(
        "Provider stream selection: allocated_provider={} actual_request_url={}",
        sanitize_sensitive_info(ctx.guard_provider_name.as_deref().unwrap_or("?")),
        sanitize_sensitive_info(resolve_request_url_for_logging(ctx.input, request_url.as_ref()).as_ref())
    );
    let defer_provider_stream_until_grace_check = should_defer_provider_open_for_grace_hold(
        ctx.provider_grace_active,
        ctx.grace_period_options.hold_stream,
        ctx.item_type,
        ctx.is_reopen,
    ) && if let Some(provider_name) = ctx.guard_provider_name.as_ref() {
        ctx.app_state.active_provider.is_over_limit(provider_name)
    } else {
        false
    };
    let is_foreign_allocation = !session_headers_belong_to_allocation(
        ctx.guard_provider_name.as_ref(),
        ctx.force_provider,
        ctx.stream_url_owner,
    );
    let session_headers = if is_foreign_allocation { None } else { session_headers };
    let opened = open_provider_stream_for_request(
        &ctx,
        &mut provider_handle,
        input_headers.as_ref(),
        session_headers,
        defer_provider_stream_until_grace_check,
        &mut request_url,
    )
    .await?;

    if is_foreign_allocation && opened.stream.is_some() {
        if let Some(token) = ctx.session_owner {
            let _ =
                ctx.app_state.active_users.update_session_provider_headers(ctx.username, token, &HashMap::new()).await;
        }
    }

    if log_enabled!(log::Level::Debug) {
        if let Some((headers, status_code, response_url, _custom_video_type)) = opened.stream_info.as_ref() {
            debug!(
                "Responding stream request {} with status {}, headers {:?}",
                sanitize_sensitive_info(response_url.as_ref().map_or(ctx.stream_url, |s| s.as_str())),
                status_code,
                headers
            );
        }
    }

    // An intentional deferred open must retain its grace allocation until body polling
    // resumes the provider request. Other failed opens release their allocation here.
    let failed_open = opened.stream.is_none()
        || matches!(
            opened.stream_info.as_ref(),
            Some((_, _, _, Some(custom))) if *custom != CustomVideoStreamType::Provisioning
        );
    let provider_handle = if failed_open && !defer_provider_stream_until_grace_check {
        drop(provider_handle.take());
        match opened.stream_info.as_ref() {
            // Finite HLS resources hand routine upstream errors (e.g. live-edge 404) to the client.
            Some((_, status, _, None)) if opened.stream.is_none() && !status.is_success() => {
                debug!("Provider answered {status} for {}", sanitize_sensitive_info(&request_url));
            }
            _ => error!("Can't open stream {}", sanitize_sensitive_info(&request_url)),
        }
        None
    } else {
        provider_handle.take()
    };

    Ok(StreamDetails {
        shared_subscriber_id: None,
        stream: opened.stream,
        stream_info: opened.stream_info,
        provider_name: ctx.guard_provider_name,
        request_url: Some(request_url),
        session_headers: session_headers.cloned(),
        provider_session_headers: opened.provider_session_headers,
        user_agent_stream_index: ctx.user_agent_stream_index,
        grace_period: ctx.grace_period_options,
        provider_grace_active: ctx.provider_grace_active,
        disable_provider_grace: false,
        reconnect_flag: opened.reconnect_flag,
        provider_handle,
        content_representation: ctx.content_representation,
        grace_resolution_context: ctx.grace_resolution_context,
        custom_reason: None,
        response_mode: ctx.stream_options.response_mode,
        session_registration: None,
        raw_response_headers: opened.raw_response_headers,
    })
}
