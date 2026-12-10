use crate::{
    defaults::is_false,
    error::{ErrorKind, TuliproxError},
    utils::{is_blank_optional_str, is_blank_optional_string},
};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProxyConfigDto {
    pub url: String,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub password: Option<String>,
}

/// One entry of the global `proxies:` list. A proxy either carries a `url` or is
/// marked `direct:`, and it names the providers, inputs and aliases it serves.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NamedProxyConfigDto {
    pub name: String,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub password: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub direct: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
}

fn prepare_proxy_fields(
    url: &mut String,
    username: &mut Option<String>,
    password: &mut Option<String>,
) -> Result<(), TuliproxError> {
    if username.is_some() || password.is_some() {
        if let (Some(raw_user), Some(raw_pass)) = (username.as_ref(), password.as_ref()) {
            let uname = raw_user.trim();
            let pwd = raw_pass.trim();
            if uname.is_empty() || pwd.is_empty() {
                return Err(TuliproxError::ConfigProxy("Proxy credentials missing".to_string()));
            }
            *username = Some(uname.to_string());
            *password = Some(pwd.to_string());
        } else {
            return Err(TuliproxError::ConfigProxy("Proxy credentials missing".to_string()));
        }
    }

    *url = url.trim().to_string();
    if url.is_empty() {
        return Err(TuliproxError::ConfigProxy("Proxy url missing".to_string()));
    }
    Ok(())
}

/// Validates one proxy url: it must parse, name a host and use a supported scheme.
///
/// Error text names only scheme, host and port so proxy credentials stay out of errors and logs.
pub fn validate_proxy_url(raw_url: &str) -> Result<(), TuliproxError> {
    let url = url::Url::parse(raw_url.trim())
        .map_err(|err| TuliproxError::ConfigProxy(format!("Invalid proxy URL: {err}")))?;
    let scheme = url.scheme().to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "socks5" | "socks5h") {
        return Err(TuliproxError::ConfigProxy(format!(
            "Unsupported proxy scheme '{scheme}' in URL: {}",
            proxy_url_target(&url, &scheme)
        )));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(TuliproxError::ConfigProxy("Invalid proxy URL: empty host".to_string()));
    }
    Ok(())
}

fn proxy_url_target(url: &url::Url, scheme: &str) -> String {
    match url.host_str() {
        Some(host) => match url.port_or_known_default() {
            Some(port) => format!("{scheme}://{host}:{port}"),
            None => format!("{scheme}://{host}"),
        },
        None => scheme.to_string(),
    }
}

fn prefix_proxy_error(err: TuliproxError, proxy_name: &str) -> TuliproxError {
    if err.kind() == ErrorKind::ConfigProxy {
        TuliproxError::ConfigProxy(format!("Proxy '{proxy_name}': {}", err.message()))
    } else {
        err
    }
}

fn trim_assignment_names(names: &mut [String]) {
    for name in names.iter_mut() {
        *name = name.trim().to_string();
    }
}

impl ProxyConfigDto {
    pub fn is_empty(&self) -> bool {
        is_blank_optional_str(self.username.as_deref())
            && is_blank_optional_str(self.password.as_deref())
            && self.url.trim().is_empty()
    }

    pub fn clean(&mut self) {
        if is_blank_optional_str(self.username.as_deref()) {
            self.username = None;
        }
        if is_blank_optional_str(self.password.as_deref()) {
            self.password = None;
        }
    }

    pub fn prepare(&mut self) -> Result<(), TuliproxError> {
        prepare_proxy_fields(&mut self.url, &mut self.username, &mut self.password)?;
        validate_proxy_url(&self.url)
    }
}

impl NamedProxyConfigDto {
    pub fn prepare(&mut self) -> Result<(), TuliproxError> {
        self.name = self.name.trim().to_string();
        if self.name.is_empty() {
            return Err(TuliproxError::ConfigProxy("Proxy name missing".to_string()));
        }
        if self.name.eq_ignore_ascii_case("default") {
            return Err(TuliproxError::ConfigProxy(format!("Proxy name '{}' is reserved", self.name)));
        }
        if self.direct {
            if !is_blank_optional_string(&self.url) {
                return Err(TuliproxError::ConfigProxy(format!(
                    "Proxy '{}' is direct and must not set a url",
                    self.name
                )));
            }
            self.url = None;
            self.username = None;
            self.password = None;
        } else {
            let Some(url) = self.url.as_mut() else {
                return Err(TuliproxError::ConfigProxy(format!("Proxy '{}' requires a url", self.name)));
            };
            prepare_proxy_fields(url, &mut self.username, &mut self.password)?;
            validate_proxy_url(url).map_err(|err| prefix_proxy_error(err, &self.name))?;
        }
        trim_assignment_names(&mut self.providers);
        trim_assignment_names(&mut self.inputs);
        trim_assignment_names(&mut self.aliases);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{NamedProxyConfigDto, ProxyConfigDto};
    use crate::{
        error::{ErrorKind, TuliproxError},
        model::ConfigDto,
    };

    fn global(url: &str) -> ProxyConfigDto { ProxyConfigDto { url: url.to_string(), username: None, password: None } }

    fn named(url: &str) -> NamedProxyConfigDto {
        NamedProxyConfigDto {
            name: "vpn".to_string(),
            url: Some(url.to_string()),
            username: None,
            password: None,
            direct: false,
            providers: Vec::new(),
            inputs: Vec::new(),
            aliases: Vec::new(),
        }
    }

    fn assert_proxy_error(err: &TuliproxError, message: &str) {
        assert_eq!(err.kind(), ErrorKind::ConfigProxy);
        assert_eq!(err.message(), message);
    }

    #[test]
    fn prepare_rejects_proxy_url_with_invalid_port() {
        let mut dto = global("http://proxy.local:99999");
        let err = dto.prepare().expect_err("invalid port must be rejected");
        assert_proxy_error(&err, "Invalid proxy URL: invalid port number");
    }

    #[test]
    fn prepare_rejects_unsupported_proxy_scheme_without_credentials() {
        let mut dto = global("ftp://alice:s3cr3tpass@proxy.local:2121");
        let err = dto.prepare().expect_err("unsupported scheme must be rejected");
        assert_proxy_error(&err, "Unsupported proxy scheme 'ftp' in URL: ftp://proxy.local:2121");
    }

    #[test]
    fn prepare_rejects_proxy_url_without_host_without_credentials() {
        let mut dto = global("socks5://alice:s3cr3tpass@:1080");
        let err = dto.prepare().expect_err("empty host must be rejected");
        assert_proxy_error(&err, "Invalid proxy URL: empty host");

        let mut dto = global("socks5:opaque");
        let err = dto.prepare().expect_err("hostless proxy url must be rejected");
        assert_proxy_error(&err, "Invalid proxy URL: empty host");
    }

    #[test]
    fn prepare_accepts_supported_proxy_schemes() {
        for url in [
            "http://localhost:8118",
            "https://proxy.example:8443",
            "socks5://127.0.0.1:1080",
            "socks5h://proxy.example",
            "HTTP://proxy.example:8080",
        ] {
            let mut dto = global(url);
            assert!(dto.prepare().is_ok(), "{url} must be accepted");
        }
    }

    #[test]
    fn named_prepare_rejects_invalid_url_with_proxy_name() {
        let mut dto = named("http://proxy.local:99999");
        let err = dto.prepare().expect_err("invalid named proxy url must be rejected");
        assert_proxy_error(&err, "Proxy 'vpn': Invalid proxy URL: invalid port number");
    }

    #[test]
    fn config_prepare_rejects_invalid_named_proxy_url_at_save_time() {
        let mut dto = ConfigDto { proxies: Some(vec![named("http://proxy.local:99999")]), ..ConfigDto::default() };
        let err = dto.prepare(false).expect_err("save-time prepare must reject the invalid proxy url");
        assert_proxy_error(&err, "Proxy 'vpn': Invalid proxy URL: invalid port number");
    }
}
