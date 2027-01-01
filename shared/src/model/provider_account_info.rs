use crate::model::{ProviderAccountIdentity, ProxyUserStatus};
use std::sync::Arc;

/// Origin of a provider account observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAccountInfoSource {
    PlaylistLogin,
    Panel,
    AliasCheck,
}

/// Account metadata forwarded from an observation source to an [`EventSink`](super::EventSink).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderAccountObservationPayload {
    pub name: Arc<str>,
    pub identity: ProviderAccountIdentity,
    pub status: Option<ProxyUserStatus>,
    pub exp_date: Option<i64>,
    pub max_connections: Option<u16>,
    pub active_connections: Option<u32>,
    pub source: ProviderAccountInfoSource,
}

/// Provider-reported account status and limits returned by the config API.
///
/// Carries display metadata only; internal identity hashes and credentials are omitted.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProviderAccountInfoDto {
    pub input_name: String,
    pub account_name: String,
    #[serde(default)]
    pub status: Option<ProxyUserStatus>,
    #[serde(default)]
    pub exp_date: Option<i64>,
    #[serde(default)]
    pub max_connections: Option<u16>,
    #[serde(default)]
    pub active_connections: Option<u32>,
    #[serde(default)]
    pub source: Option<ProviderAccountInfoSource>,
    #[serde(default)]
    pub observed_at: Option<i64>,
    #[serde(default)]
    pub last_check_at: Option<i64>,
    #[serde(default)]
    pub last_check_error: Option<String>,
}
