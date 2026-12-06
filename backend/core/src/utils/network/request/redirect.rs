use super::{
    get_local_file_content, is_retryable_text_response_status, perform_backoff, read_text_response_with_body_options,
    send_input_with_retry_and_provider_policy_with_manual_redirects_and_cookie_store_result,
    should_retry_text_body_error, sleep_before_text_body_retry, text_body_retry_values, text_response_status_error,
    RequestFetchOptions, TextContentFetchOptions,
};
use crate::{
    model::{AppConfig, InputSource},
    utils::{
        cookie_store::{origin_key, ProviderSessionCookieStore, ProviderSessionHeaders},
        persist_file,
    },
};
use log::log_enabled;
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderValue, COOKIE};
use shared::{error::string_to_io_error, model::format_elapsed_time, utils::sanitize_sensitive_info};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    hash::BuildHasher,
    io::{Error, ErrorKind},
    path::PathBuf,
    sync::Arc,
};
use url::Url;

pub(super) fn is_failover_redirect(url: &Url, patterns: &[Arc<Regex>]) -> bool {
    let redirect_url = url.as_str();
    patterns.iter().any(|pattern| pattern.is_match(redirect_url))
}

#[allow(clippy::too_many_lines)]
async fn get_remote_content_with_manual_redirects_and_options(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    input: &InputSource,
    headers: Option<&HeaderMap>,
    url: &Url,
    max_redirects: usize,
    options: RequestFetchOptions,
) -> Result<(String, String), Error> {
    get_remote_content_with_manual_redirects_and_headers_and_options(
        app_config,
        client,
        input,
        headers,
        url,
        max_redirects,
        TextContentFetchOptions::with_request_options(options),
    )
    .await
    .map(|(content, response_url, _)| (content, response_url))
}

async fn get_remote_content_with_manual_redirects_and_headers_and_options(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    input: &InputSource,
    headers: Option<&HeaderMap>,
    url: &Url,
    max_redirects: usize,
    options: TextContentFetchOptions,
) -> Result<(String, String, HeaderMap), Error> {
    let (max_attempts, backoff_ms, backoff_multiplier) = text_body_retry_values(app_config, options.body);
    let attempt_options = if max_attempts > 1 { options.request.without_resource_retries() } else { options.request };

    // Manual redirects retain their own credential-scrubbing loop inside each caller-owned logical attempt.
    for attempt in 0..max_attempts {
        let response = match send_input_with_retry_and_provider_policy_with_manual_redirects_and_cookie_store_result(
            app_config,
            client,
            input,
            headers,
            url,
            max_redirects,
            attempt_options,
            options.cookie_store.as_deref(),
        )
        .await
        {
            Ok(result) => result.response,
            Err(error) if should_retry_text_body_error(&error) && attempt + 1 < max_attempts => {
                sleep_before_text_body_retry(attempt, backoff_ms, backoff_multiplier, &error).await;
                continue;
            }
            Err(error) => return Err(error),
        };
        let status = response.status();
        if !status.is_success() {
            if is_retryable_text_response_status(status) && attempt + 1 < max_attempts {
                perform_backoff(attempt, backoff_ms, backoff_multiplier, &response).await;
                continue;
            }
            return Err(text_response_status_error(status, url));
        }
        match read_text_response_with_body_options(response, options.body).await {
            Ok(result) => return Ok(result),
            Err(error) if should_retry_text_body_error(&error) && attempt + 1 < max_attempts => {
                sleep_before_text_body_retry(attempt, backoff_ms, backoff_multiplier, &error).await;
            }
            Err(error) => return Err(error),
        }
    }
    Err(string_to_io_error("Text response body retry attempts exhausted"))
}

/// Whether following a redirect from `from` to `to` moves the request from `https` to plain `http`.
pub(super) fn is_https_downgrade(from: &Url, to: &Url) -> bool {
    from.scheme().eq_ignore_ascii_case("https") && to.scheme().eq_ignore_ascii_case("http")
}

/// Refuses a redirect that downgrades `https` to `http` when `options` ask for it.
///
/// The message names the two schemes and hosts only, never the path or query, so a token carried in
/// either cannot reach a log through this error.
pub(super) fn reject_https_downgrade(from: &Url, to: &Url, options: RequestFetchOptions) -> Result<(), Error> {
    if options.rejects_https_downgrade() && is_https_downgrade(from, to) {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "Refusing redirect from {}://{} to {}://{}: it would downgrade https to http",
                from.scheme(),
                from.host_str().unwrap_or("?"),
                to.scheme(),
                to.host_str().unwrap_or("?")
            ),
        ));
    }
    Ok(())
}

pub(super) fn same_origin(lhs: &Url, rhs: &Url) -> bool {
    lhs.scheme().eq_ignore_ascii_case(rhs.scheme())
        && lhs.host_str() == rhs.host_str()
        && lhs.port_or_known_default() == rhs.port_or_known_default()
}

/// Reports whether a request header may be retained when the target origin changes.
pub fn is_safe_cross_origin_redirect_header(key: &str) -> bool {
    key.eq_ignore_ascii_case("accept")
        || key.eq_ignore_ascii_case("accept-encoding")
        || key.eq_ignore_ascii_case("accept-language")
        || key.eq_ignore_ascii_case("user-agent")
        || key.eq_ignore_ascii_case("range")
        || key.eq_ignore_ascii_case("if-range")
        || key.eq_ignore_ascii_case("icy-metadata")
}

pub(super) fn strip_sensitive_headers_for_cross_origin_redirect(headers: &mut HashMap<String, String>) {
    headers.retain(|key, _| is_safe_cross_origin_redirect_header(key));
}

/// Request header container whose `Cookie` header can be read and replaced on manual redirect hops.
pub trait RedirectCookieHeaders {
    fn cookie_header(&self) -> Option<Cow<'_, str>>;
    fn set_cookie_header(&mut self, value: Option<String>);
}

impl RedirectCookieHeaders for HeaderMap {
    fn cookie_header(&self) -> Option<Cow<'_, str>> {
        let mut values = self.get_all(COOKIE).iter().filter_map(|value| value.to_str().ok()).filter(|v| !v.is_empty());
        let first = values.next()?;
        let Some(second) = values.next() else {
            return Some(Cow::Borrowed(first));
        };
        let mut joined = format!("{first}; {second}");
        for rest in values {
            joined.push_str("; ");
            joined.push_str(rest);
        }
        Some(Cow::Owned(joined))
    }

    fn set_cookie_header(&mut self, value: Option<String>) {
        match value.and_then(|raw| HeaderValue::from_str(&raw).ok()) {
            Some(header_value) => {
                self.insert(COOKIE, header_value);
            }
            None => {
                self.remove(COOKIE);
            }
        }
    }
}

impl<S: BuildHasher> RedirectCookieHeaders for HashMap<String, String, S> {
    fn cookie_header(&self) -> Option<Cow<'_, str>> {
        if let Some(value) = self.get("cookie") {
            return (!value.is_empty()).then_some(Cow::Borrowed(value.as_str()));
        }
        self.iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("cookie"))
            .and_then(|(_, value)| (!value.is_empty()).then_some(Cow::Borrowed(value.as_str())))
    }

    fn set_cookie_header(&mut self, value: Option<String>) {
        self.retain(|key, _| !key.eq_ignore_ascii_case("cookie"));
        if let Some(cookie) = value {
            self.insert("cookie".to_string(), cookie);
        }
    }
}

#[derive(Clone, Debug, Default)]
struct RedirectCookieJarInner {
    store: ProviderSessionCookieStore,
    /// `name=value` pairs of the seed per origin, expired ones included. A request header pair equal
    /// to one of them was taken from the session store, so the jar re-selects it on every hop.
    seed_pairs: HashMap<String, HashSet<String>>,
    /// Pairs the previous hop took from the jar. They are rebuilt from the store on the next hop, so
    /// a cookie that a redirect deleted is not sent again.
    written: Vec<String>,
}

/// Per-request cookie jar for manual redirect loops.
///
/// Clones an optional session store copy-on-write, records `Set-Cookie` headers from redirect
/// responses, and re-selects the `Cookie` header for each hop without mutating caller state.
/// Header pairs that came from neither the seed nor the jar are configured cookies: they stay on
/// same-origin hops unless a jar cookie of the same name applies to the next URL.
#[derive(Clone, Debug, Default)]
pub struct RedirectCookieJar {
    inner: Option<Box<RedirectCookieJarInner>>,
}

impl RedirectCookieJar {
    pub fn new(seed: Option<&ProviderSessionCookieStore>) -> Self {
        let inner = seed.filter(|store| !store.is_empty()).map(|store| {
            let seed_pairs =
                store.cookie_pairs_by_origin().map(|(origin, pairs)| (origin.to_string(), pairs.collect())).collect();
            Box::new(RedirectCookieJarInner { store: store.clone(), seed_pairs, written: Vec::new() })
        });
        Self { inner }
    }

    pub fn observe_redirect(&mut self, response_url: &Url, response_headers: &HeaderMap) {
        let response = ProviderSessionHeaders::from_response(response_headers, HashMap::new());
        if response.cookies.is_empty() {
            return;
        }
        self.inner.get_or_insert_with(Box::default).store.update(response_url, &response);
    }

    pub fn rebind(&mut self, cookie_header: Option<&str>, next_url: &Url) -> Option<String> {
        let header_pairs = cookie_header.into_iter().flat_map(|raw| raw.split(';')).map(str::trim);
        let Some(inner) = self.inner.as_deref_mut() else {
            let pairs: Vec<&str> = header_pairs.filter(|pair| !pair.is_empty()).collect();
            return (!pairs.is_empty()).then(|| pairs.join("; "));
        };

        let jar_pairs = inner.store.cookie_pairs_for(next_url);
        let seed = origin_key(next_url).and_then(|origin| inner.seed_pairs.get(&origin));
        let mut pairs: Vec<&str> = header_pairs
            .filter(|pair| {
                !pair.is_empty()
                    && !inner.written.iter().any(|written| written == pair)
                    && !seed.is_some_and(|seed| seed.contains(*pair))
                    && !jar_pairs.iter().any(|jar| cookie_pair_name(jar) == cookie_pair_name(pair))
            })
            .collect();
        pairs.extend(jar_pairs.iter().map(String::as_str));
        let result = (!pairs.is_empty()).then(|| pairs.join("; "));
        inner.written = jar_pairs;
        result
    }

    pub fn apply_redirect_hop<H: RedirectCookieHeaders>(
        &mut self,
        response_url: &Url,
        response_headers: &HeaderMap,
        next_url: &Url,
        request_headers: &mut H,
    ) {
        self.observe_redirect(response_url, response_headers);
        if self.inner.is_none() {
            // No jar cookies: the request headers already hold the configured cookies for this hop.
            return;
        }
        let rebound = {
            let current = request_headers.cookie_header();
            self.rebind(current.as_deref(), next_url)
        };
        request_headers.set_cookie_header(rebound);
    }
}

fn cookie_pair_name(pair: &str) -> &str { pair.split_once('=').map_or(pair, |(name, _)| name).trim() }

pub async fn download_text_content_with_manual_redirects(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    input: &InputSource,
    headers: Option<&HeaderMap>,
    persist_filepath: Option<PathBuf>,
    trace_log: bool,
    max_redirects: usize,
) -> Result<(String, String), Error> {
    Box::pin(download_text_content_with_manual_redirects_and_options(
        app_config,
        client,
        input,
        headers,
        persist_filepath,
        trace_log,
        max_redirects,
        RequestFetchOptions::default(),
    ))
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn download_text_content_with_manual_redirects_and_options(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    input: &InputSource,
    headers: Option<&HeaderMap>,
    persist_filepath: Option<PathBuf>,
    trace_log: bool,
    max_redirects: usize,
    options: RequestFetchOptions,
) -> Result<(String, String), Error> {
    let start_time = tokio::time::Instant::now();
    let result = if let Ok(url) = input.url.parse::<url::Url>() {
        let result = if url.scheme() == "file" {
            match url.to_file_path() {
                Ok(file_path) => get_local_file_content(&file_path).await.map(|content| (content, url.to_string())),
                Err(()) => Err(string_to_io_error(format!("Unknown file {}", sanitize_sensitive_info(&input.url)))),
            }
        } else {
            get_remote_content_with_manual_redirects_and_options(
                app_config,
                client,
                input,
                headers,
                &url,
                max_redirects,
                options,
            )
            .await
        };
        match result {
            Ok((content, response_url)) => {
                if persist_filepath.is_some() {
                    persist_file(persist_filepath, &content).await;
                }
                Ok((content, response_url))
            }
            Err(err) => Err(err),
        }
    } else {
        Err(string_to_io_error(format!("Malformed URL {}", sanitize_sensitive_info(&input.url))))
    };

    let level = if trace_log { log::Level::Trace } else { log::Level::Debug };
    if log_enabled!(level) {
        if let Ok((_content, response_url)) = result.as_ref() {
            log::log!(
                level,
                "Request took: {} {}",
                format_elapsed_time(start_time.elapsed().as_secs()),
                sanitize_sensitive_info(response_url.as_str())
            );
        }
    }

    result
}

pub async fn download_text_content_with_manual_redirects_and_headers(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    input: &InputSource,
    headers: Option<&HeaderMap>,
    trace_log: bool,
    max_redirects: usize,
) -> Result<(String, String, HeaderMap), Error> {
    Box::pin(download_text_content_with_manual_redirects_and_headers_and_options(
        app_config,
        client,
        input,
        headers,
        trace_log,
        max_redirects,
        TextContentFetchOptions::default(),
    ))
    .await
}

pub async fn download_text_content_with_manual_redirects_and_headers_and_options(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    input: &InputSource,
    headers: Option<&HeaderMap>,
    trace_log: bool,
    max_redirects: usize,
    options: TextContentFetchOptions,
) -> Result<(String, String, HeaderMap), Error> {
    let start_time = tokio::time::Instant::now();
    let result = if let Ok(url) = input.url.parse::<url::Url>() {
        let result = if url.scheme() == "file" {
            match url.to_file_path() {
                Ok(file_path) => {
                    get_local_file_content(&file_path).await.map(|content| (content, url.to_string(), HeaderMap::new()))
                }
                Err(()) => Err(string_to_io_error(format!("Unknown file {}", sanitize_sensitive_info(&input.url)))),
            }
        } else {
            get_remote_content_with_manual_redirects_and_headers_and_options(
                app_config,
                client,
                input,
                headers,
                &url,
                max_redirects,
                options,
            )
            .await
        };
        result
    } else {
        Err(string_to_io_error(format!("Malformed URL {}", sanitize_sensitive_info(&input.url))))
    };

    let level = if trace_log { log::Level::Trace } else { log::Level::Debug };
    if log_enabled!(level) {
        if let Ok((_, response_url, _)) = result.as_ref() {
            log::log!(
                level,
                "Request took: {} {}",
                format_elapsed_time(start_time.elapsed().as_secs()),
                sanitize_sensitive_info(response_url.as_str())
            );
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::{is_https_downgrade, reject_https_downgrade};
    use crate::utils::request::RequestFetchOptions;
    use std::io::ErrorKind;
    use url::Url;

    fn url(value: &str) -> Url { Url::parse(value).expect("test url parses") }

    #[test]
    fn only_https_to_http_is_a_downgrade() {
        assert!(is_https_downgrade(&url("https://a.example/x"), &url("http://a.example/x")));
        assert!(is_https_downgrade(&url("HTTPS://a.example/x"), &url("HTTP://b.example/y")));
        assert!(!is_https_downgrade(&url("http://a.example/x"), &url("https://a.example/x")));
        assert!(!is_https_downgrade(&url("http://a.example/x"), &url("http://b.example/x")));
        assert!(!is_https_downgrade(&url("https://a.example/x"), &url("https://b.example/x")));
    }

    #[test]
    fn the_default_options_still_follow_a_downgrade() {
        let result = reject_https_downgrade(
            &url("https://a.example/x"),
            &url("http://a.example/x"),
            RequestFetchOptions::default(),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn a_downgrade_is_rejected_when_requested_and_the_message_hides_the_query() {
        let options = RequestFetchOptions::default().with_reject_https_downgrade(true);
        let error = reject_https_downgrade(
            &url("https://a.example/x?token=abc"),
            &url("http://b.example/y?token=abc"),
            options,
        )
        .expect_err("a downgrade must be refused");
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        let message = error.to_string();
        assert!(message.contains("a.example") && message.contains("b.example"));
        assert!(!message.contains("abc") && !message.contains("/y"), "message leaked url detail: {message}");
    }

    #[test]
    fn an_upgrade_is_allowed_even_when_downgrades_are_rejected() {
        let options = RequestFetchOptions::default().with_reject_https_downgrade(true);
        assert!(reject_https_downgrade(&url("http://a.example/"), &url("https://a.example/"), options).is_ok());
    }

    fn set_cookie_headers(values: &[&str]) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        for value in values {
            headers.append(
                reqwest::header::SET_COOKIE,
                reqwest::header::HeaderValue::from_str(value).expect("valid set-cookie header"),
            );
        }
        headers
    }

    #[test]
    fn redirect_cookie_jar_keeps_absent_header_when_jar_is_empty() {
        let mut jar = super::RedirectCookieJar::new(None);
        assert_eq!(jar.rebind(None, &url("https://origin.example/b")), None);
        assert_eq!(jar.rebind(Some("  ;  "), &url("https://origin.example/b")), None);
    }

    #[test]
    fn redirect_cookie_jar_drops_seeded_cookie_on_path_mismatch_and_keeps_configured_cookie() {
        let mut seed = crate::utils::ProviderSessionCookieStore::default();
        let entry = url("https://origin.example/a/master.m3u8");
        seed.update(
            &entry,
            &crate::utils::ProviderSessionHeaders::from_response(
                &set_cookie_headers(&["sid=only-a; Path=/a"]),
                std::collections::HashMap::new(),
            ),
        );

        let mut jar = super::RedirectCookieJar::new(Some(&seed));
        assert_eq!(jar.rebind(Some("sid=only-a"), &url("https://origin.example/b/media.m3u8")), None);
        assert_eq!(
            jar.rebind(Some("cfg=1; sid=only-a"), &url("https://origin.example/b/media.m3u8")),
            Some("cfg=1".to_string())
        );
        assert_eq!(
            jar.rebind(Some("cfg=1; sid=only-a"), &url("https://origin.example/a/sub/media.m3u8")),
            Some("cfg=1; sid=only-a".to_string())
        );
    }

    #[test]
    fn redirect_cookie_jar_drops_seeded_cookie_that_expired_before_the_hop() {
        let entry = url("https://origin.example/a/master.m3u8");
        let mut expired = crate::utils::ProviderSessionCookieStore::default();
        expired.update(
            &entry,
            &crate::utils::ProviderSessionHeaders::from_response(
                &set_cookie_headers(&["sid=stale; Path=/; Max-Age=60", "keep=1; Path=/"]),
                std::collections::HashMap::new(),
            ),
        );
        expired.expire_cookie_for_test(&entry, "sid");
        let mut jar = super::RedirectCookieJar::new(Some(&expired));
        assert_eq!(
            jar.rebind(Some("cfg=1; sid=stale; keep=1"), &url("https://origin.example/b")),
            Some("cfg=1; keep=1".to_string())
        );
    }

    #[test]
    fn redirect_cookie_jar_keeps_configured_cookie_whose_name_only_matches_a_seed_cookie() {
        let mut seed = crate::utils::ProviderSessionCookieStore::default();
        seed.update(
            &url("https://origin.example/a/master.m3u8"),
            &crate::utils::ProviderSessionHeaders::from_response(
                &set_cookie_headers(&["sid=provider; Path=/a"]),
                std::collections::HashMap::new(),
            ),
        );
        let mut jar = super::RedirectCookieJar::new(Some(&seed));
        // Same name, other value: a configured cookie, kept while no jar cookie of that name applies.
        assert_eq!(
            jar.rebind(Some("sid=configured"), &url("https://origin.example/b/media.m3u8")),
            Some("sid=configured".to_string())
        );
        // An applicable jar cookie of the same name takes precedence.
        assert_eq!(
            jar.rebind(Some("sid=configured"), &url("https://origin.example/a/media.m3u8")),
            Some("sid=provider".to_string())
        );
    }

    #[test]
    fn redirect_cookie_jar_drops_a_cookie_that_a_later_redirect_deletes() {
        let mut jar = super::RedirectCookieJar::new(None);
        let hop1 = url("https://origin.example/one");
        let hop2 = url("https://origin.example/two");
        let hop3 = url("https://origin.example/three");
        jar.observe_redirect(&hop1, &set_cookie_headers(&["fresh=1; Path=/"]));
        let header = jar.rebind(Some("cfg=1"), &hop2);
        assert_eq!(header.as_deref(), Some("cfg=1; fresh=1"));
        jar.observe_redirect(&hop2, &set_cookie_headers(&["fresh=1; Path=/; Max-Age=0"]));
        assert_eq!(jar.rebind(header.as_deref(), &hop3), Some("cfg=1".to_string()));
    }

    #[test]
    fn redirect_cookie_jar_applies_redirect_set_cookie_and_honors_max_age_zero_and_malformed_values() {
        let mut jar = super::RedirectCookieJar::new(None);
        let hop1 = url("https://origin.example/login");
        let hop2 = url("https://origin.example/app/start.m3u8");
        let hop3 = url("https://origin.example/app/final.m3u8");

        jar.observe_redirect(
            &hop1,
            &set_cookie_headers(&[
                "sid=established; Path=/app",
                "=missing-name; Path=/",
                "foreign=bad; Domain=other.example; Path=/",
            ]),
        );
        let header = jar.rebind(Some("cfg=1"), &hop2);
        assert_eq!(header.as_deref(), Some("cfg=1; sid=established"));

        jar.observe_redirect(&hop2, &set_cookie_headers(&["sid=gone; Path=/app; Max-Age=0"]));
        assert_eq!(jar.rebind(header.as_deref(), &hop3), Some("cfg=1".to_string()));
    }

    #[test]
    fn redirect_cookie_jar_isolates_origins_and_blocks_secure_cookie_on_http_downgrade() {
        let mut jar = super::RedirectCookieJar::new(None);
        let secure_entry = url("https://origin.example/entry.m3u8");
        jar.observe_redirect(&secure_entry, &set_cookie_headers(&["sid=secure-only; Secure; Path=/"]));

        // Cross-origin and scheme-downgrade targets never receive origin.example's HTTPS cookie.
        assert_eq!(jar.rebind(None, &url("https://cdn.example/target.m3u8")), None);
        assert_eq!(jar.rebind(None, &url("http://origin.example/target.m3u8")), None);

        // Even if an HTTP redirect attempts to set a Secure cookie on plain HTTP, it is not sent over HTTP.
        let plain_entry = url("http://origin.example/entry.m3u8");
        jar.observe_redirect(&plain_entry, &set_cookie_headers(&["sid=secure-http; Secure; Path=/"]));
        assert_eq!(jar.rebind(None, &url("http://origin.example/target.m3u8")), None);
    }
}
