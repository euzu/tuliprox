use crate::model::macros;
use shared::model::{NamedProxyConfigDto, ProxyConfigDto};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    pub url: String,
    pub username: Option<String>,
    pub password: Option<String>,
}

/// A configured outgoing proxy together with the objects it serves.
#[derive(Debug, Clone)]
pub struct NamedProxyConfig {
    pub name: Arc<str>,
    /// Direct connection; no proxy is involved and no url is configured.
    pub direct: bool,
    pub proxy: Option<ProxyConfig>,
    pub providers: Vec<Arc<str>>,
    pub inputs: Vec<Arc<str>>,
    pub aliases: Vec<Arc<str>>,
}

impl NamedProxyConfig {
    /// The selection this proxy stands for.
    #[must_use]
    pub fn selection(&self) -> ProxySelection {
        if self.direct {
            ProxySelection::Direct
        } else {
            ProxySelection::Named(Arc::clone(&self.name))
        }
    }
}

/// Outgoing route chosen for one request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum ProxySelection {
    /// The global `proxy:`.
    #[default]
    Default,
    Direct,
    Named(Arc<str>),
}

macros::from_impl!(ProxyConfig);
impl From<&ProxyConfigDto> for ProxyConfig {
    fn from(dto: &ProxyConfigDto) -> Self {
        Self { url: dto.url.clone(), username: dto.username.clone(), password: dto.password.clone() }
    }
}

impl From<&ProxyConfig> for ProxyConfigDto {
    fn from(dto: &ProxyConfig) -> Self {
        Self { url: dto.url.clone(), username: dto.username.clone(), password: dto.password.clone() }
    }
}

fn arc_str_vec(names: &[String]) -> Vec<Arc<str>> { names.iter().map(|name| Arc::from(name.as_str())).collect() }

macros::from_impl!(NamedProxyConfig);
impl From<&NamedProxyConfigDto> for NamedProxyConfig {
    fn from(dto: &NamedProxyConfigDto) -> Self {
        Self {
            name: Arc::from(dto.name.as_str()),
            direct: dto.direct,
            proxy: dto.url.as_ref().map(|url| ProxyConfig {
                url: url.clone(),
                username: dto.username.clone(),
                password: dto.password.clone(),
            }),
            providers: arc_str_vec(&dto.providers),
            inputs: arc_str_vec(&dto.inputs),
            aliases: arc_str_vec(&dto.aliases),
        }
    }
}

impl From<&NamedProxyConfig> for NamedProxyConfigDto {
    fn from(cfg: &NamedProxyConfig) -> Self {
        Self {
            name: cfg.name.to_string(),
            url: cfg.proxy.as_ref().map(|proxy| proxy.url.clone()),
            username: cfg.proxy.as_ref().and_then(|proxy| proxy.username.clone()),
            password: cfg.proxy.as_ref().and_then(|proxy| proxy.password.clone()),
            direct: cfg.direct,
            providers: cfg.providers.iter().map(ToString::to_string).collect(),
            inputs: cfg.inputs.iter().map(ToString::to_string).collect(),
            aliases: cfg.aliases.iter().map(ToString::to_string).collect(),
        }
    }
}
