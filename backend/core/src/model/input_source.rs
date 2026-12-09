use crate::model::{ConfigInput, ConfigProvider, ProxyManager, ProxySelection, ProxySnapshot};
use shared::model::InputFetchMethod;
use std::{collections::HashMap, sync::Arc};

/// Represents an input source for fetching content.
///
/// When created from a `ConfigInput` that uses the `provider://` scheme,
/// the provider context is preserved to enable URL failover on errors.
#[derive(Clone, Debug)]
pub struct InputSource {
    pub name: Arc<str>,
    pub url: String,
    /// The provider associated with this input, if the URL uses `provider://` scheme.
    /// This enables failover to alternative URLs when the current URL fails.
    pub provider: Option<Arc<ConfigProvider>>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub method: InputFetchMethod,
    pub headers: HashMap<String, String>,
    /// Route resolved for this account when the source was built.
    pub proxy_selection: ProxySelection,
}

impl InputSource {
    /// Creates a new `InputSource` with a different URL while preserving provider context.
    ///
    /// The provider is preserved so that failover can occur even when the URL
    /// is derived from the original (e.g., adding query parameters, changing paths).
    pub fn with_url(&self, url: String) -> Self {
        Self {
            name: self.name.clone(),
            url,
            provider: self.provider.clone(),
            username: self.username.clone(),
            password: self.password.clone(),
            method: self.method,
            headers: self.headers.clone(),
            proxy_selection: self.proxy_selection.clone(),
        }
    }

    #[must_use]
    pub fn with_proxy_selection(mut self, proxy_selection: ProxySelection) -> Self {
        self.proxy_selection = proxy_selection;
        self
    }

    /// Returns the provider for this input source, if available.
    ///
    /// This can be used to pass to `send_with_retry_and_provider` for failover support.
    #[inline]
    pub fn get_provider(&self) -> Option<&Arc<ConfigProvider>> { self.provider.as_ref() }

    /// Creates an `InputSource` for the account this `ConfigInput` stands for.
    ///
    /// Without a proxy manager the default route is the only one this context can use.
    pub fn for_input(input: &ConfigInput, proxies: Option<&ProxyManager>) -> Self {
        Self::for_input_in(input, proxies.map(ProxyManager::snapshot).as_deref())
    }

    /// Like [`Self::for_input`], routed by `snapshot`. A caller that also needs the client for the
    /// route takes it from the same snapshot, so both belong to one reload.
    pub fn for_input_in(input: &ConfigInput, snapshot: Option<&ProxySnapshot>) -> Self {
        let provider = input.get_resolve_provider(&input.url);
        let proxy_selection = snapshot.map_or(ProxySelection::Default, |snapshot| {
            snapshot.resolve(&input.name, None, provider.as_ref().map(|p| p.name.as_ref()))
        });
        Self {
            name: input.name.clone(),
            url: input.url.clone(),
            provider,
            username: input.username.clone(),
            password: input.password.clone(),
            method: input.method,
            headers: input.headers.clone(),
            proxy_selection,
        }
    }

    /// Creates an `InputSource` from a `ConfigInput` and a concrete request URL.
    ///
    /// If `request_url` uses the `provider://` scheme, the provider is resolved
    /// specifically for that URL from `input.get_resolve_provider(&request_url)`.
    /// If the profile is unknown, `provider` will be `None` (it never borrows an unrelated
    /// playlist profile).
    /// Plain HTTP URLs keep the provider context from the input if present.
    pub fn for_request_url(input: &ConfigInput, request_url: String, proxies: Option<&ProxyManager>) -> Self {
        Self::for_request_url_for_account(input, request_url, proxies, None)
    }

    /// Creates an `InputSource` from a `ConfigInput`, a concrete request URL, and the serving account name.
    pub fn for_request_url_for_account(
        input: &ConfigInput,
        request_url: String,
        proxies: Option<&ProxyManager>,
        account_name: Option<&str>,
    ) -> Self {
        Self::for_request_url_for_account_in(
            input,
            request_url,
            proxies.map(ProxyManager::snapshot).as_deref(),
            account_name,
        )
    }

    /// Like [`Self::for_request_url`], routed by `snapshot`.
    pub fn for_request_url_in(input: &ConfigInput, request_url: String, snapshot: Option<&ProxySnapshot>) -> Self {
        Self::for_request_url_for_account_in(input, request_url, snapshot, None)
    }

    /// Like [`Self::for_request_url_for_account`], routed by `snapshot`.
    pub fn for_request_url_for_account_in(
        input: &ConfigInput,
        request_url: String,
        snapshot: Option<&ProxySnapshot>,
        account_name: Option<&str>,
    ) -> Self {
        let mut source = Self::for_input_in(input, snapshot);
        source.url = request_url;
        if source.url.starts_with(shared::utils::PROVIDER_SCHEME_PREFIX) {
            source.provider = input.get_resolve_provider(&source.url);
        }
        if let Some(snapshot) = snapshot {
            source.proxy_selection = if source.url.starts_with(shared::utils::PROVIDER_SCHEME_PREFIX) {
                snapshot.resolve(&source.name, account_name, source.provider.as_ref().map(|p| p.name.as_ref()))
            } else {
                snapshot.resolve_account(input, account_name)
            };
        }
        source
    }
}
