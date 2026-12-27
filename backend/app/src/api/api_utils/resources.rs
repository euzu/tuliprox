use super::{
    force_stream_response, get_headers_from_request, get_hls_playback_ttl_secs, is_hop_by_hop_response_header,
    media_server_image_error_status, open_media_server_image_resource, redirect,
    resource_limiter::acquire_resource_host_permit, serve_file, try_unwrap_body, ForceStreamRequestContext,
    HeaderFilter, RedirectSigningItem, ResourceFetchPolicy, StreamResponseMode, RESOURCE_ATTEMPT_TIMEOUT,
    RESOURCE_REDIRECT_LIMIT,
};
use crate::{
    api::model::{tee_stream, AppState, StreamDetails, StreamError, UserSession},
    auth::Fingerprint,
    model::{ConfigInput, PlaybackKind, ProxyRoute, ProxySelection},
    utils::{
        async_file_writer, classify_output_resource_url, classify_resource_hop, create_new_file_for_write, request,
        request::{
            classify_resource_destination, send_with_retry_and_provider_policy_with_options_for_route,
            send_with_retry_and_provider_policy_with_options_for_selection, RequestFetchOptions, ResourceDestination,
        },
        trace_if_enabled, LRUResourceCache, ResourceHop,
    },
};
use arc_swap::ArcSwapOption;
use axum::{
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
};
use bytes::Bytes;
use futures::{Stream, TryStreamExt};
use log::{debug, error, warn};
use shared::{
    model::{InputFetchMethod, PlaylistItemType, ResourceOutputPolicy, StreamChannel},
    utils::sanitize_sensitive_info,
};
use std::{
    collections::HashMap,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll, Waker},
    time::Duration,
};
use tokio::sync::{watch, OwnedSemaphorePermit, RwLock};
use url::Url;

pub(crate) async fn force_hls_resource_response(
    fingerprint: &Fingerprint,
    app_state: &Arc<AppState>,
    user_session: &UserSession,
    stream_channel: StreamChannel,
    mut ctx: ForceStreamRequestContext<'_>,
    grace_mode: Option<crate::api::model::GraceMode>,
) -> axum::response::Response {
    // `resolve_stream_channel` classified the item with `hls_playback_kind`, like the manifest paths.
    let kind = if stream_channel.item_type == PlaylistItemType::Catchup {
        PlaybackKind::Catchup
    } else {
        PlaybackKind::LiveHls
    };
    ctx.session_reservation_ttl_secs = get_hls_playback_ttl_secs(app_state, kind);
    force_stream_response(
        fingerprint,
        app_state,
        user_session,
        stream_channel,
        ctx,
        grace_mode,
        StreamResponseMode::HlsResource,
    )
    .await
}

/// Status a finite HLS resource answers with instead of a fallback body, or `None` on success.
pub(super) fn hls_resource_failure_status(stream_details: &StreamDetails) -> Option<StatusCode> {
    match stream_details.stream_info.as_ref() {
        Some((_, status, _, _)) if !status.is_success() => Some(*status),
        Some((_, _, _, Some(_))) => Some(StatusCode::SERVICE_UNAVAILABLE),
        _ if stream_details.custom_reason.is_some() => Some(StatusCode::SERVICE_UNAVAILABLE),
        _ if !stream_details.has_stream() => Some(StatusCode::BAD_GATEWAY),
        _ => None,
    }
}

pub(super) fn get_add_cache_content(
    res_url: &str,
    mime_type: Option<String>,
    cache: &Arc<ArcSwapOption<RwLock<LRUResourceCache>>>,
) -> Arc<dyn Fn(usize) + Send + Sync> {
    let resource_url = String::from(res_url);
    let cache = Arc::clone(cache);
    let add_cache_content: Arc<dyn Fn(usize) + Send + Sync> = Arc::new(move |size| {
        let res_url = resource_url.clone();
        let mime_type = mime_type.clone();
        // todo spawn, replace with unboundchannel
        let cache = Arc::clone(&cache);
        tokio::spawn(async move {
            if let Some(cache) = cache.load().as_ref() {
                let _ = cache.write().await.add_content(&res_url, mime_type, size);
            }
        });
    });
    add_cache_content
}

pub(super) fn get_mime_type(headers: &HeaderMap, resource_url: &str) -> Option<String> {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok()) // Option<&str>
        .map(ToString::to_string) // Option<String>
        .or_else(|| {
            // fallback to guess
            mime_guess::from_path(resource_url).first_raw().map(ToString::to_string)
        })
}

/// Body stream whose transfer owns the host permit until it ends.
///
/// A watcher task owns the permit. The stream reports every received byte to
/// the watcher, which resets its idle deadline, so a slow but active download
/// stays counted. The watcher releases the permit exactly once: when the
/// stream ends or errors (its sender is dropped), when the stream is dropped,
/// or when no byte arrives for the idle timeout. Only a transfer whose last
/// poll waits for the upstream is ended at the idle timeout; when nobody
/// reads (the client stopped, or the tee is blocked by its receiver) only the
/// permit goes and the transfer continues on the next poll.
struct PermitBodyStream<S> {
    inner: Option<S>,
    activity: Option<watch::Sender<tokio::time::Instant>>,
    ended: Arc<AtomicBool>,
    // True while the last poll returned Pending: the reader waits for the upstream.
    waiting: Arc<AtomicBool>,
    waker: Arc<Mutex<Option<Waker>>>,
    done: bool,
}

impl<S: Unpin> PermitBodyStream<S> {
    /// Drops the inner stream and the activity sender, which releases the permit in the watcher.
    fn finish(mut self: Pin<&mut Self>) {
        self.done = true;
        self.activity.take();
        self.inner.take();
    }
}

impl<S: Stream<Item = Result<Bytes, StreamError>> + Unpin> Stream for PermitBodyStream<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.done {
            return Poll::Ready(None);
        }
        if self.ended.load(Ordering::SeqCst) {
            self.as_mut().finish();
            // An error, not a normal end: neither the client nor the cache may take the part for the whole.
            return Poll::Ready(Some(Err(StreamError::Stream("upstream sent no data".to_string()))));
        }
        let Some(inner) = self.inner.as_mut() else {
            return Poll::Ready(None);
        };
        match Pin::new(inner).poll_next(cx) {
            Poll::Ready(Some(Ok(bytes))) => {
                self.waiting.store(false, Ordering::SeqCst);
                if !bytes.is_empty() {
                    if let Some(activity) = self.activity.as_ref() {
                        activity.send_modify(|instant| *instant = tokio::time::Instant::now());
                    }
                }
                Poll::Ready(Some(Ok(bytes)))
            }
            Poll::Ready(Some(Err(err))) => {
                self.as_mut().finish();
                Poll::Ready(Some(Err(err)))
            }
            Poll::Ready(None) => {
                self.as_mut().finish();
                Poll::Ready(None)
            }
            Poll::Pending => {
                self.waiting.store(true, Ordering::SeqCst);
                if let Ok(mut slot) = self.waker.lock() {
                    *slot = Some(cx.waker().clone());
                }
                // The watcher may have ended the transfer before the waker was stored.
                if self.ended.load(Ordering::SeqCst) {
                    cx.waker().wake_by_ref();
                }
                Poll::Pending
            }
        }
    }
}

fn with_permit_held<S>(stream: S, permit: Option<OwnedSemaphorePermit>) -> PermitBodyStream<S> {
    let ended = Arc::new(AtomicBool::new(false));
    let waiting = Arc::new(AtomicBool::new(false));
    let waker: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
    let Some(permit) = permit else {
        return PermitBodyStream { inner: Some(stream), activity: None, ended, waiting, waker, done: false };
    };
    let (activity_tx, mut activity_rx) = watch::channel(tokio::time::Instant::now());
    tokio::spawn({
        let ended = Arc::clone(&ended);
        let waiting = Arc::clone(&waiting);
        let waker = Arc::clone(&waker);
        async move {
            // The task owns the permit until the wait ends: the body ended, errored or was
            // dropped (the activity sender is gone), or no byte arrived for the idle timeout.
            let _permit = permit;
            let mut deadline = *activity_rx.borrow() + RESOURCE_ATTEMPT_TIMEOUT;
            loop {
                tokio::select! {
                    () = tokio::time::sleep_until(deadline) => {
                        // A late watcher can miss the newest byte: measure from the latest activity.
                        let latest = *activity_rx.borrow() + RESOURCE_ATTEMPT_TIMEOUT;
                        if latest > tokio::time::Instant::now() {
                            deadline = latest;
                        } else if waiting.load(Ordering::SeqCst) {
                            // A byte can land between the activity read and this check: measure once more.
                            let latest = *activity_rx.borrow() + RESOURCE_ATTEMPT_TIMEOUT;
                            if latest > tokio::time::Instant::now() {
                                deadline = latest;
                            } else {
                                ended.store(true, Ordering::SeqCst);
                                if let Ok(mut slot) = waker.lock() {
                                    if let Some(waker) = slot.take() {
                                        waker.wake();
                                    }
                                }
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                    changed = activity_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        deadline = *activity_rx.borrow() + RESOURCE_ATTEMPT_TIMEOUT;
                    }
                }
            }
        }
    });
    PermitBodyStream { inner: Some(stream), activity: Some(activity_tx), ended, waiting, waker, done: false }
}

pub(super) async fn build_resource_stream_response(
    app_state: &Arc<AppState>,
    cache_key: Option<&str>,
    fetch_policy: ResourceFetchPolicy,
    resource_url: &str,
    response: reqwest::Response,
    permit: Option<OwnedSemaphorePermit>,
) -> axum::response::Response {
    let sanitized_resource_url = sanitize_sensitive_info(resource_url);
    let status = response.status();
    let mut response_builder = axum::response::Response::builder().status(status);
    let mime_type = get_mime_type(response.headers(), resource_url);
    let has_content_range = response.headers().contains_key(header::CONTENT_RANGE);
    for (key, value) in response.headers() {
        if !is_hop_by_hop_response_header(key)
            && (fetch_policy == ResourceFetchPolicy::Public
                || matches!(
                    *key,
                    header::CONTENT_TYPE
                        | header::CONTENT_LENGTH
                        | header::CONTENT_ENCODING
                        | header::CONTENT_RANGE
                        | header::ACCEPT_RANGES
                        | header::ETAG
                        | header::LAST_MODIFIED
                        | header::CACHE_CONTROL
                ))
        {
            response_builder = response_builder.header(key, value);
        }
    }

    if !response_builder.headers_ref().is_some_and(|h| h.contains_key(header::CACHE_CONTROL)) {
        response_builder = response_builder.header(header::CACHE_CONTROL, "public, max-age=14400");
    }

    let byte_stream = with_permit_held(response.bytes_stream().map_err(|err| StreamError::reqwest(&err)), permit);
    // Cache only complete responses (200 OK without Content-Range)
    let can_cache = status == StatusCode::OK && !has_content_range;
    if can_cache {
        if let Some(cache_key) = cache_key {
            debug!("Caching eligible resource stream {sanitized_resource_url}");
            let cache_resource_path = if let Some(cache) = app_state.cache.load().as_ref() {
                Some(cache.write().await.store_path(cache_key, mime_type.as_deref()))
            } else {
                None
            };
            if let Some(resource_path) = cache_resource_path {
                match create_new_file_for_write(&resource_path).await {
                    Ok(file) => {
                        debug!("Persisting resource stream {sanitized_resource_url} to {}", resource_path.display());
                        let writer = async_file_writer(file);
                        let add_cache_content = get_add_cache_content(cache_key, mime_type, &app_state.cache);
                        // The permit rides on the upstream stream inside the tee, so a cache
                        // download that continues after a client disconnect stays counted.
                        let tee = tee_stream(byte_stream, writer, &resource_path, add_cache_content);
                        return try_unwrap_body!(response_builder.body(axum::body::Body::from_stream(tee)));
                    }
                    Err(err) => {
                        warn!(
                            "Failed to create cache file {} for {sanitized_resource_url}: {err}",
                            resource_path.display()
                        );
                    }
                }
            } else {
                debug!(
                    "Resource cache unavailable; streaming response for {sanitized_resource_url} without persistence"
                );
            }
        }
    }

    try_unwrap_body!(response_builder.body(axum::body::Body::from_stream(byte_stream)))
}

/// Whether outbound requests of this selection may leave through a proxy, including one provided by
/// the environment for the default selection, because the public resource client honours both.
pub(super) fn proxy_in_use_for_selection(app_state: &Arc<AppState>, selection: &ProxySelection) -> bool {
    match selection {
        ProxySelection::Default => {
            app_state.app_config.config.load().proxy.is_some() || crate::model::proxy_env_present()
        }
        ProxySelection::Direct => false,
        ProxySelection::Named(_) => true,
    }
}

#[cfg(test)]
pub(super) async fn fetch_resource_with_timeout(
    app_state: &Arc<AppState>,
    url: &Url,
    fetch_policy: ResourceFetchPolicy,
    resource_url: &str,
    req_headers: &HashMap<String, Vec<u8>>,
    input: Option<&ConfigInput>,
    attempt_timeout: Duration,
) -> Option<axum::response::Response> {
    fetch_resource_with_timeout_and_selection(
        app_state,
        url,
        fetch_policy,
        resource_url,
        req_headers,
        input,
        None,
        attempt_timeout,
    )
    .await
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
pub(super) async fn fetch_resource_with_timeout_and_selection(
    app_state: &Arc<AppState>,
    url: &Url,
    fetch_policy: ResourceFetchPolicy,
    resource_url: &str,
    req_headers: &HashMap<String, Vec<u8>>,
    input: Option<&ConfigInput>,
    proxy_route: Option<&ProxyRoute>,
    attempt_timeout: Duration,
) -> Option<axum::response::Response> {
    let cache_key = fetch_policy.cache_key(resource_url);
    let config = app_state.app_config.config.load();
    let default_user_agent = config.default_user_agent.clone();
    drop(config);

    let disabled_headers = app_state.get_disabled_headers();
    let mut current_url = url.clone();
    let mut current_headers = req_headers.clone();
    let mut current_input = input;
    let mut method = input.map_or(InputFetchMethod::GET, |i| i.method);
    let fetch_options = RequestFetchOptions::with_attempt_idle_timeout(attempt_timeout)
        .without_resource_retries()
        .with_header_timeout_only();

    // The route belongs to the account that started the request and survives its redirects, including
    // one to another host, where only the request headers are reduced.
    let route = match proxy_route {
        Some(route) => Some(Arc::new(route.clone())),
        None => match input {
            Some(input) => match app_state.route_for_account(input, None) {
                Ok(route) => Some(Arc::new(route)),
                Err(err) => {
                    error!("Resource input has no proxy route for {}: {err}", sanitize_sensitive_info(resource_url));
                    return None;
                }
            },
            None => app_state.proxy_snapshot().route(ProxySelection::Default).ok().map(Arc::new),
        },
    };
    let selection = tuliprox_core::model::selection_of(route.as_deref());

    for redirects in 0..=RESOURCE_REDIRECT_LIMIT {
        // Every hop is classified on its own, so a redirect cannot move a request past the local-address
        // guard of its destination.
        let hop = classify_resource_hop(current_url.as_str(), proxy_in_use_for_selection(app_state, selection)).await;
        if hop == ResourceHop::Blocked {
            debug!("Refused resource destination local to this host: {}", sanitize_sensitive_info(resource_url));
            return None;
        }
        let use_proxy_aware_client = hop == ResourceHop::ViaProxy;
        let http_client = if use_proxy_aware_client {
            let Some(route) = route.as_ref() else {
                error!("Resource proxy route is unavailable for {}", sanitize_sensitive_info(resource_url));
                return None;
            };
            route.clients.resource_public_no_redirect.clone()
        } else {
            app_state.http_clients.resource_no_redirect.load().as_ref().clone()
        };
        let provider_config = current_input.and_then(|i| i.get_resolve_provider(current_url.as_str()));
        let permit =
            if let Some(host) = current_url.host_str() { acquire_resource_host_permit(host).await } else { None };
        let send = |resolved_url: &url::Url| {
            request::get_client_request(
                &http_client,
                method,
                current_input.map(|i| &i.headers),
                resolved_url,
                Some(&current_headers),
                disabled_headers.as_ref(),
                default_user_agent.as_deref(),
            )
        };
        let result = match route.as_deref() {
            Some(route) => {
                send_with_retry_and_provider_policy_with_options_for_route(
                    &app_state.app_config,
                    &current_url,
                    provider_config.as_ref(),
                    route,
                    // Hand redirects back instead of retrying them: the loop below follows them itself, so that
                    // every hop is classified and no client-side redirect policy decides where the request ends.
                    true,
                    true,
                    fetch_options,
                    send,
                )
                .await
            }
            None => {
                send_with_retry_and_provider_policy_with_options_for_selection(
                    &app_state.app_config,
                    &current_url,
                    provider_config.as_ref(),
                    selection,
                    true,
                    true,
                    fetch_options,
                    send,
                )
                .await
            }
        };
        let response = match result {
            // The single-attempt path hands HTTP error statuses back as responses; treat them as a failed
            // fetch, as the retrying path did.
            Ok(response) if response.status().is_client_error() || response.status().is_server_error() => {
                debug!(
                    "Resource fetch failed for {}: status {}",
                    sanitize_sensitive_info(resource_url),
                    response.status()
                );
                return None;
            }
            Ok(response) => response,
            Err(err) => {
                debug!(
                    "Resource fetch failed for {}: {}",
                    sanitize_sensitive_info(resource_url),
                    sanitize_sensitive_info(&err.to_string())
                );
                return None;
            }
        };

        let status = response.status();
        if status.is_redirection() {
            if redirects == RESOURCE_REDIRECT_LIMIT {
                debug!("Resource redirect limit reached for {}", sanitize_sensitive_info(resource_url));
                return None;
            }
            let next_url = response
                .headers()
                .get(header::LOCATION)
                .and_then(|location| location.to_str().ok())
                .and_then(|location| response.url().join(location).ok());
            let Some(next_url) = next_url else {
                debug!("Resource redirect has no usable location for {}", sanitize_sensitive_info(resource_url));
                return None;
            };
            let same_origin = response.url().scheme() == next_url.scheme()
                && response.url().host_str() == next_url.host_str()
                && response.url().port_or_known_default() == next_url.port_or_known_default();
            if !same_origin {
                current_headers.retain(|key, _| request::is_safe_cross_origin_redirect_header(key));
                current_input = None;
            }
            if !matches!(status, StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT) {
                method = InputFetchMethod::GET;
            }
            current_url = next_url;
            // A redirect hop releases its permit at once. The next hop takes the permit of its own host.
            drop(permit);
            continue;
        }

        if status.is_success() {
            return Some(
                build_resource_stream_response(app_state, cache_key, fetch_policy, resource_url, response, permit)
                    .await,
            );
        }

        return None;
    }
    None
}

/// Whether `source` and `resource` share scheme, host and port.
pub fn is_same_origin(source: &str, resource: &Url) -> bool {
    Url::parse(source).is_ok_and(|source| {
        source.scheme() == resource.scheme()
            && source.host_str() == resource.host_str()
            && source.port_or_known_default() == resource.port_or_known_default()
    })
}

pub fn resource_input_for_url<'a>(input: Option<&'a ConfigInput>, resource_url: &str) -> Option<&'a ConfigInput> {
    let input = input?;
    let resource = Url::parse(resource_url).ok()?;
    is_same_origin(&input.url, &resource).then_some(input)
}

/// The origin URL of `input` that serves `resource`: its own URL, or for a `provider://` URL
/// the matching URL of its provider.
fn resource_origin_for(input: &ConfigInput, url: &str, resource: &Url) -> Option<String> {
    match input.get_resolve_provider(url) {
        Some(provider) => {
            provider.urls.iter().find(|provider_url| is_same_origin(provider_url, resource)).map(ToString::to_string)
        }
        None => is_same_origin(url, resource).then(|| url.to_string()),
    }
}

/// The account of an input that serves a resource: the origin to narrow the input to, the
/// account the resource belongs to and whether the resource carries that account's credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResourceInputMatch<'a> {
    pub origin: String,
    pub account_name: Option<&'a str>,
    pub credential_match: bool,
}

/// The account of `input` that serves `resource`. The credentials the resource carries decide
/// the account when accounts share an origin; without them the first origin match wins, with
/// the more specific account base of the core matcher ahead of it.
pub(crate) fn resource_input_match<'a>(input: &'a ConfigInput, resource: &Url) -> Option<ResourceInputMatch<'a>> {
    let mut first_origin: Option<ResourceInputMatch<'a>> = None;
    let mut credential_origin: Option<ResourceInputMatch<'a>> = None;
    let mut consider_origin =
        |base: &str, username: Option<&String>, password: Option<&String>, account_name: Option<&'a str>| {
            let Some(origin) = resource_origin_for(input, base, resource) else { return };
            let credential_match = crate::model::url_carries_account_credentials(
                resource.as_str(),
                username.map(String::as_str),
                password.map(String::as_str),
            );
            let candidate = ResourceInputMatch { origin, account_name, credential_match };
            if credential_match {
                if credential_origin.is_none() {
                    credential_origin = Some(candidate);
                }
            } else if first_origin.is_none() {
                first_origin = Some(candidate);
            }
        };
    consider_origin(&input.url, input.username.as_ref(), input.password.as_ref(), None);
    for alias in input.aliases.as_deref().unwrap_or_default().iter().filter(|alias| alias.enabled) {
        consider_origin(&alias.url, alias.username.as_ref(), alias.password.as_ref(), Some(alias.name.as_ref()));
    }

    let mut core_match: Option<ResourceInputMatch<'a>> = None;
    if let Some(matched) = input.matched_account_by_url(resource.as_str()) {
        let usable = matched.is_none_or(|name| {
            input
                .aliases
                .as_deref()
                .unwrap_or_default()
                .iter()
                .any(|alias| alias.enabled && alias.name.as_ref() == name)
        });
        if usable {
            if let Some((base, username, password)) = input.get_matched_config_by_url(resource.as_str()) {
                core_match = Some(ResourceInputMatch {
                    origin: resource_origin_for(input, base, resource).unwrap_or_else(|| base.to_string()),
                    account_name: matched,
                    credential_match: crate::model::url_carries_account_credentials(
                        resource.as_str(),
                        username.map(String::as_str),
                        password.map(String::as_str),
                    ),
                });
            }
        }
    }
    if core_match.as_ref().is_some_and(|matched| matched.credential_match) {
        return core_match;
    }
    credential_origin.or(core_match).or(first_origin)
}

/// Narrows `input` to the origin that serves `resource_url` and resolves its account route.
/// `provider://` and alias origins are matched against the resource before the narrowing.
fn resource_input_and_route(
    app_state: &AppState,
    input: Option<&ConfigInput>,
    resource_url: &str,
) -> Result<(Option<ConfigInput>, Option<ProxyRoute>), shared::error::TuliproxError> {
    let Some(input) = input else { return Ok((None, None)) };
    let Ok(resource) = Url::parse(resource_url) else { return Ok((None, None)) };
    let Some(matched) = resource_input_match(input, &resource) else {
        return Ok((None, None));
    };
    let route = app_state.route_for_account(input, matched.account_name)?;
    let mut narrowed = input.clone();
    narrowed.url = matched.origin;
    Ok((Some(narrowed), Some(route)))
}

/// The cached copy of `cache_key`, if the resource cache holds one.
async fn cached_resource_response(app_state: &Arc<AppState>, cache_key: &str) -> Option<axum::response::Response> {
    let cache = app_state.cache.load();
    let cache = cache.as_ref()?;
    let (resource_path, mime_type) = cache.write().await.get_content(cache_key)?;
    trace_if_enabled!("Responding resource from cache {}", sanitize_sensitive_info(cache_key));
    Some(
        serve_file(
            &resource_path,
            mime_type.unwrap_or_else(|| mime::APPLICATION_OCTET_STREAM.to_string()),
            Some("public, max-age=14400"),
        )
        .await
        .into_response(),
    )
}

/// `signing` names the item for signed redirects. Only a redirect to a server of the input itself is
/// signed: a logo often lies on a public image host, which must not receive a valid token.
pub(crate) async fn resource_redirect_or_proxy(
    app_state: &Arc<AppState>,
    resource_url: &str,
    req_headers: &HeaderMap,
    input: Option<&ConfigInput>,
    signing: Option<RedirectSigningItem<'_>>,
) -> axum::response::Response {
    let Some(resource_url) = shared::model::persisted_resource_url(resource_url) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let resource_url = resource_url.as_ref();
    if shared::model::is_internal_resource_path(resource_url) {
        return redirect(resource_url).into_response();
    }
    if resource_url.starts_with("media-server://image/") {
        return resource_response(app_state, ResourceFetchPolicy::NonPublic, resource_url, req_headers, None)
            .await
            .into_response();
    }
    let Ok(url) = Url::parse(resource_url) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if !matches!(url.scheme(), "http" | "https") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(host) = url.host_str() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if classify_resource_destination(host).await == ResourceDestination::Public {
        if let (Some(item), Some(input)) = (signing, input) {
            if resource_input_match(input, &url).is_some() {
                return match item.sign_without_template(input, resource_url) {
                    Ok(signed_url) => redirect(&signed_url).into_response(),
                    Err(status) => status.into_response(),
                };
            }
        }
        redirect(resource_url).into_response()
    } else {
        resource_proxy_response(app_state, resource_url, req_headers, input).await
    }
}

pub async fn resource_proxy_response(
    app_state: &Arc<AppState>,
    resource_url: &str,
    req_headers: &HeaderMap,
    input: Option<&ConfigInput>,
) -> axum::response::Response {
    let Ok((input, route)) = resource_input_and_route(app_state, input, resource_url) else {
        warn!(
            "Resource input has no proxy route in the current configuration: {}",
            sanitize_sensitive_info(resource_url)
        );
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    resource_proxy_response_with_selection(app_state, resource_url, req_headers, input.as_ref(), route.as_ref()).await
}

pub async fn resource_proxy_response_with_selection(
    app_state: &Arc<AppState>,
    resource_url: &str,
    req_headers: &HeaderMap,
    input: Option<&ConfigInput>,
    proxy_route: Option<&ProxyRoute>,
) -> axum::response::Response {
    let Some(resource_url) = shared::model::persisted_resource_url(resource_url) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let resource_url = resource_url.as_ref();
    // An exact cache entry is served whatever its destination class. The core
    // caches public destinations only, so any other entry was stored by a
    // plugin's `cache-image`, fetched under the network grant the admin approved.
    if let Some(cached) = cached_resource_response(app_state, resource_url).await {
        return cached;
    }
    let input = resource_input_for_url(input, resource_url);
    match classify_output_resource_url(resource_url).await {
        ResourceOutputPolicy::Direct if shared::model::is_internal_resource_path(resource_url) => {
            redirect(resource_url).into_response()
        }
        ResourceOutputPolicy::Direct => resource_response_with_selection(
            app_state,
            ResourceFetchPolicy::Public,
            resource_url,
            req_headers,
            input,
            proxy_route,
        )
        .await
        .into_response(),
        ResourceOutputPolicy::Proxy => resource_response_with_selection(
            app_state,
            ResourceFetchPolicy::NonPublic,
            resource_url,
            req_headers,
            input,
            proxy_route,
        )
        .await
        .into_response(),
        ResourceOutputPolicy::Blocked => StatusCode::FORBIDDEN.into_response(),
    }
}

/// Callers must pass an already-decoded resource URL (not a `resource://v1/` locator).
/// [`resource_redirect_or_proxy`] and [`resource_proxy_response`] handle the decode before
/// dispatching here; XMLTV and Web-UI endpoints pass URLs from authenticated tokens.
pub async fn resource_response(
    app_state: &Arc<AppState>,
    fetch_policy: ResourceFetchPolicy,
    resource_url: &str,
    req_headers: &HeaderMap,
    input: Option<&ConfigInput>,
) -> impl IntoResponse + Send {
    resource_response_with_selection(app_state, fetch_policy, resource_url, req_headers, input, None).await
}

async fn resource_response_with_selection(
    app_state: &Arc<AppState>,
    fetch_policy: ResourceFetchPolicy,
    resource_url: &str,
    req_headers: &HeaderMap,
    input: Option<&ConfigInput>,
    proxy_route: Option<&ProxyRoute>,
) -> impl IntoResponse + Send {
    if resource_url.is_empty() {
        return StatusCode::NO_CONTENT.into_response();
    }

    if resource_url.starts_with("media-server://image/") {
        return match open_media_server_image_resource(app_state, resource_url).await {
            Ok(response) => response,
            Err(err) => {
                let status = media_server_image_error_status(&err);
                match status {
                    StatusCode::BAD_REQUEST => warn!("Invalid media-server image resource URL: {err}"),
                    StatusCode::NOT_FOUND => debug!("Media-server image resource was not found: {err}"),
                    _ => error!("Can't open media-server image from upstream: {err}"),
                }
                status.into_response()
            }
        };
    }
    let filter: HeaderFilter = Some(Box::new(request::is_safe_cross_origin_redirect_header));
    let req_headers = get_headers_from_request(req_headers, &filter);
    if let Some(cache_key) = fetch_policy.cache_key(resource_url) {
        if let Some(cached) = cached_resource_response(app_state, cache_key).await {
            return cached;
        }
    }
    trace_if_enabled!("Try to fetch resource {}", sanitize_sensitive_info(resource_url));
    if let Ok(url) = Url::parse(resource_url) {
        // A resource URL is chosen by playlist or EPG content, so the destination is never fetched
        // blindly: an address local to this host (loopback, link-local, cloud metadata) would turn
        // the proxy into a reader for the proxy host itself. Private network destinations stay
        // allowed, because self-hosted services are the reason this route exists.
        let Some(host) = url.host_str() else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        if classify_resource_destination(host).await == ResourceDestination::Blocked {
            debug!("Refused resource destination local to this host: {}", sanitize_sensitive_info(resource_url));
            return StatusCode::FORBIDDEN.into_response();
        }
        if let Some(resp) = fetch_resource_with_timeout_and_selection(
            app_state,
            &url,
            fetch_policy,
            resource_url,
            &req_headers,
            input,
            proxy_route,
            RESOURCE_ATTEMPT_TIMEOUT,
        )
        .await
        {
            return resp;
        }
        // Upstream failure after retries
        return StatusCode::BAD_GATEWAY.into_response();
    }
    error!("Url is malformed {}", sanitize_sensitive_info(resource_url));
    StatusCode::BAD_REQUEST.into_response()
}

#[cfg(test)]
mod permit_tests {
    use super::*;
    use bytes::Bytes;
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
        task::Waker,
    };
    use tokio::sync::Semaphore;

    type ControlledItems = Arc<Mutex<VecDeque<Result<Bytes, StreamError>>>>;

    /// Stream whose items the test pushes one by one.
    struct ControlledStream {
        items: ControlledItems,
        waker: Arc<Mutex<Option<Waker>>>,
    }

    impl ControlledStream {
        fn new() -> (Self, ControlledItems) {
            let items = Arc::new(Mutex::new(VecDeque::new()));
            (Self { items: Arc::clone(&items), waker: Arc::new(Mutex::new(None)) }, items)
        }
    }

    impl Stream for ControlledStream {
        type Item = Result<Bytes, StreamError>;

        fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            if let Some(item) = self.items.lock().expect("items lock").pop_front() {
                return Poll::Ready(Some(item));
            }
            if let Ok(mut slot) = self.waker.lock() {
                *slot = Some(cx.waker().clone());
            }
            Poll::Pending
        }
    }

    fn poll<S>(stream: &mut S, cx: &mut Context<'_>) -> Poll<Option<S::Item>>
    where
        S: Stream + Unpin,
    {
        Pin::new(stream).poll_next(cx)
    }

    async fn pump() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    fn one_permit() -> Arc<Semaphore> { Arc::new(Semaphore::new(1)) }

    #[tokio::test(start_paused = true)]
    async fn slow_active_transfer_keeps_permit_until_idle() {
        let semaphore = one_permit();
        let permit = semaphore.clone().acquire_owned().await.expect("permit");
        let (inner, items) = ControlledStream::new();
        let mut stream = with_permit_held(inner, Some(permit));
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);

        for gap_secs in [10_u64, 10, 10] {
            items.lock().expect("items lock").push_back(Ok(Bytes::from_static(b"chunk")));
            assert!(
                matches!(poll(&mut stream, &mut cx), Poll::Ready(Some(Ok(ref bytes))) if &**bytes == b"chunk"),
                "chunk is delivered"
            );
            assert_eq!(semaphore.available_permits(), 0, "active transfer holds its permit");
            tokio::time::advance(Duration::from_secs(gap_secs)).await;
            pump().await;
            assert_eq!(semaphore.available_permits(), 0, "permit survives past the total attempt timeout");
        }

        // The reader waits for the upstream and no byte arrives for the idle
        // timeout: the transfer ends and frees the permit.
        assert!(matches!(poll(&mut stream, &mut cx), Poll::Pending), "the reader waits");
        tokio::time::advance(RESOURCE_ATTEMPT_TIMEOUT + Duration::from_secs(1)).await;
        pump().await;
        assert!(matches!(poll(&mut stream, &mut cx), Poll::Ready(Some(Err(_)))), "idle transfer ends with an error");
        assert_eq!(semaphore.available_permits(), 1, "idle end releases the permit exactly once");
        assert!(matches!(poll(&mut stream, &mut cx), Poll::Ready(None)));
        assert_eq!(semaphore.available_permits(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unread_transfer_releases_only_the_permit_and_continues_when_read_again() {
        let semaphore = one_permit();
        let permit = semaphore.clone().acquire_owned().await.expect("permit");
        let (inner, items) = ControlledStream::new();
        let mut stream = with_permit_held(inner, Some(permit));
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);

        items.lock().expect("items lock").push_back(Ok(Bytes::from_static(b"first")));
        assert!(matches!(poll(&mut stream, &mut cx), Poll::Ready(Some(Ok(ref bytes))) if &**bytes == b"first"));

        // Nobody polls for longer than the idle timeout: the permit goes, the transfer stays.
        tokio::time::advance(RESOURCE_ATTEMPT_TIMEOUT + Duration::from_secs(1)).await;
        pump().await;
        assert_eq!(semaphore.available_permits(), 1, "idle releases the permit");

        items.lock().expect("items lock").push_back(Ok(Bytes::from_static(b"second")));
        assert!(
            matches!(poll(&mut stream, &mut cx), Poll::Ready(Some(Ok(ref bytes))) if &**bytes == b"second"),
            "the transfer continues when the client reads again"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_watcher_rechecks_the_latest_activity_before_ending_a_waiting_transfer() {
        // Repeated: the watcher select can take either ready branch, and only the
        // recheck keeps the transfer alive when the sleep branch wins.
        for _ in 0..20 {
            let semaphore = one_permit();
            let permit = semaphore.clone().acquire_owned().await.expect("permit");
            let (inner, items) = ControlledStream::new();
            let mut stream = with_permit_held(inner, Some(permit));
            let waker = futures::task::noop_waker();
            let mut cx = Context::from_waker(&waker);

            assert!(matches!(poll(&mut stream, &mut cx), Poll::Pending), "the client waits for the upstream");
            tokio::time::advance(Duration::from_secs(14)).await;
            items.lock().expect("items lock").push_back(Ok(Bytes::from_static(b"chunk")));
            assert!(matches!(poll(&mut stream, &mut cx), Poll::Ready(Some(Ok(_)))), "a byte arrives");
            assert!(matches!(poll(&mut stream, &mut cx), Poll::Pending), "waiting again");

            // The watcher runs late, past the deadline of the old activity: it must
            // measure from the latest byte, not end the transfer at the old deadline.
            tokio::time::advance(Duration::from_secs(2)).await;
            pump().await;
            assert_eq!(semaphore.available_permits(), 0, "latest activity keeps the transfer");

            items.lock().expect("items lock").push_back(Ok(Bytes::from_static(b"next")));
            assert!(
                matches!(poll(&mut stream, &mut cx), Poll::Ready(Some(Ok(ref bytes))) if &**bytes == b"next"),
                "no spurious end from the old deadline"
            );

            // Waiting since the last byte: the idle timeout from that byte ends it.
            assert!(matches!(poll(&mut stream, &mut cx), Poll::Pending));
            tokio::time::advance(RESOURCE_ATTEMPT_TIMEOUT + Duration::from_secs(1)).await;
            pump().await;
            assert!(
                matches!(poll(&mut stream, &mut cx), Poll::Ready(Some(Err(_)))),
                "idle while waiting ends with an error"
            );
            assert_eq!(semaphore.available_permits(), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stream_error_releases_permit_once() {
        let semaphore = one_permit();
        let permit = semaphore.clone().acquire_owned().await.expect("permit");
        let (inner, items) = ControlledStream::new();
        let mut stream = with_permit_held(inner, Some(permit));
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);

        items.lock().expect("items lock").push_back(Err(StreamError::Stream("boom".to_string())));
        assert!(matches!(poll(&mut stream, &mut cx), Poll::Ready(Some(Err(_)))), "error is delivered");
        pump().await;
        assert_eq!(semaphore.available_permits(), 1, "error releases the permit");
        assert!(matches!(poll(&mut stream, &mut cx), Poll::Ready(None)), "stream ends after the error");
        assert_eq!(semaphore.available_permits(), 1, "permit released exactly once");
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_stream_releases_permit() {
        let semaphore = one_permit();
        let permit = semaphore.clone().acquire_owned().await.expect("permit");
        let (inner, _items) = ControlledStream::new();
        let stream = with_permit_held(inner, Some(permit));
        assert_eq!(semaphore.available_permits(), 0);
        drop(stream);
        pump().await;
        assert_eq!(semaphore.available_permits(), 1, "drop releases the permit");
    }
}
