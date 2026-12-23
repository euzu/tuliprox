//! Legacy User API value schemas, and the normalized recovery record they
//! all migrate into.
//!
//! Two independent version axes meet here, and confusing them is the main
//! hazard:
//!
//! - The **container** version is the B+Tree storage format (1, 2 or 3).
//!   It decides how to open the file at all.
//! - The **value** version is the positional layout of the record inside
//!   (V1 through V8). It decides how to read a record once the file is open.
//!
//! Any container may hold any value version, so the supported matrix is all
//! 21 combinations. Neither axis can be inferred from the other.
//!
//! The `StoredApiUserV1`..`StoredApiUserV7` types are the historical layouts,
//! defined only here: two definitions of the same legacy record would drift,
//! and a drifted legacy decoder silently loses user data. **Field order is load-bearing** — these are decoded
//! positionally from `MessagePack`, so reordering a field reinterprets every
//! stored record.
//!
//! [`ApiUserRecovery`] is the field-named normalized form. It exists so a
//! future change to the current credential type is a migration rather than a
//! loss: recovery records carry their names, so they can be migrated
//! forward, while the positional legacy layouts cannot.

use crate::user_repository::StoredProxyUserCredentials;
use serde_json::Value;
use shared::model::{ClusterFlags, NetworkAccessDto, ProxyByNetworkDto, ProxyType, ProxyUserStatus};
use std::{io, path::Path};
use tuliprox_btree::{
    BPlusTreeRecoveryJournal, RecoveryBatch, RecoveryOpenReport, RecoveryOperation, RecoveryPaths, RecoveryPolicy,
    RecoverySchema,
};

/// B+Tree storage container versions this importer can read.
#[cfg(test)]
pub(crate) const SUPPORTED_CONTAINER_VERSIONS: [u16; 3] = [1, 2, 3];

/// Positional value layouts this importer can read, newest first.
///
/// Detection tries newest first: an older layout is a prefix of a newer one
/// in several cases, so trying oldest first would match a truncated read of
/// a newer record and silently drop its trailing fields.
#[cfg(test)]
pub(crate) const SUPPORTED_VALUE_VERSIONS: [u8; 8] = [8, 7, 6, 5, 4, 3, 2, 1];

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredApiUserV1 {
    pub target: String,
    pub username: String,
    pub password: String,
    pub token: Option<String>,
    pub proxy: ProxyType,
    pub server: Option<String>,
    pub epg_timeshift: Option<String>,
    pub created_at: Option<i64>,
    pub exp_date: Option<i64>,
    pub max_connections: Option<u32>,
    pub status: Option<ProxyUserStatus>,
    pub ui_enabled: bool,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredApiUserV2 {
    pub target: String,
    pub username: String,
    pub password: String,
    pub token: Option<String>,
    pub proxy: ProxyType,
    pub server: Option<String>,
    pub epg_timeshift: Option<String>,
    pub epg_request_timeshift: Option<String>,
    pub created_at: Option<i64>,
    pub exp_date: Option<i64>,
    pub max_connections: Option<u32>,
    pub status: Option<ProxyUserStatus>,
    pub ui_enabled: bool,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredApiUserV3 {
    pub target: String,
    pub username: String,
    pub password: String,
    pub token: Option<String>,
    pub proxy: ProxyType,
    pub server: Option<String>,
    pub epg_timeshift: Option<String>,
    pub epg_request_timeshift: Option<String>,
    pub created_at: Option<i64>,
    pub exp_date: Option<i64>,
    pub max_connections: Option<u32>,
    pub status: Option<ProxyUserStatus>,
    pub ui_enabled: bool,
    pub comment: Option<String>,
    pub priority: Option<i8>,
}

impl StoredApiUserV3 {
    pub(crate) fn from_v2(v2: &StoredApiUserV2) -> Self {
        Self {
            target: v2.target.clone(),
            username: v2.username.clone(),
            password: v2.password.clone(),
            token: v2.token.clone(),
            proxy: v2.proxy,
            server: v2.server.clone(),
            epg_timeshift: v2.epg_timeshift.clone(),
            epg_request_timeshift: v2.epg_request_timeshift.clone(),
            created_at: v2.created_at,
            exp_date: v2.exp_date,
            max_connections: v2.max_connections,
            status: v2.status,
            ui_enabled: v2.ui_enabled,
            comment: v2.comment.clone(),
            priority: None,
        }
    }

    pub(crate) fn from_v1(v1: &StoredApiUserV1) -> Self {
        Self {
            target: v1.target.clone(),
            username: v1.username.clone(),
            password: v1.password.clone(),
            token: v1.token.clone(),
            proxy: v1.proxy,
            server: v1.server.clone(),
            epg_timeshift: v1.epg_timeshift.clone(),
            epg_request_timeshift: None,
            created_at: v1.created_at,
            exp_date: v1.exp_date,
            max_connections: v1.max_connections,
            status: v1.status,
            ui_enabled: v1.ui_enabled,
            comment: v1.comment.clone(),
            priority: None,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredApiUserV4 {
    pub target: String,
    pub username: String,
    pub password: String,
    pub token: Option<String>,
    pub proxy: ProxyType,
    pub server: Option<String>,
    pub epg_timeshift: Option<String>,
    pub epg_request_timeshift: Option<String>,
    pub created_at: Option<i64>,
    pub exp_date: Option<i64>,
    pub max_connections: Option<u32>,
    pub status: Option<ProxyUserStatus>,
    pub ui_enabled: bool,
    pub comment: Option<String>,
    pub priority: Option<i8>,
    pub soft_connections: Option<u16>,
    pub soft_priority: Option<i8>,
}

impl StoredApiUserV4 {
    pub(crate) fn from_v3(v3: &StoredApiUserV3) -> Self {
        Self {
            target: v3.target.clone(),
            username: v3.username.clone(),
            password: v3.password.clone(),
            token: v3.token.clone(),
            proxy: v3.proxy,
            server: v3.server.clone(),
            epg_timeshift: v3.epg_timeshift.clone(),
            epg_request_timeshift: v3.epg_request_timeshift.clone(),
            created_at: v3.created_at,
            exp_date: v3.exp_date,
            max_connections: v3.max_connections,
            status: v3.status,
            ui_enabled: v3.ui_enabled,
            comment: v3.comment.clone(),
            priority: v3.priority,
            soft_connections: None,
            soft_priority: None,
        }
    }

    pub(crate) fn from_v2(v2: &StoredApiUserV2) -> Self { Self::from_v3(&StoredApiUserV3::from_v2(v2)) }

    pub(crate) fn from_v1(v1: &StoredApiUserV1) -> Self { Self::from_v3(&StoredApiUserV3::from_v1(v1)) }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredApiUserV5 {
    pub target: String,
    pub username: String,
    pub password: String,
    pub token: Option<String>,
    pub proxy: ProxyType,
    pub server: Option<String>,
    pub epg_timeshift: Option<String>,
    pub epg_request_timeshift: Option<String>,
    pub created_at: Option<i64>,
    pub exp_date: Option<i64>,
    pub max_connections: Option<u32>,
    pub status: Option<ProxyUserStatus>,
    pub output_clusters: ClusterFlags,
    pub ui_enabled: bool,
    pub comment: Option<String>,
    pub priority: Option<i8>,
    pub soft_connections: Option<u16>,
    pub soft_priority: Option<i8>,
}

impl StoredApiUserV5 {
    pub(crate) fn from_v4(v4: &StoredApiUserV4) -> Self {
        Self {
            target: v4.target.clone(),
            username: v4.username.clone(),
            password: v4.password.clone(),
            token: v4.token.clone(),
            proxy: v4.proxy,
            server: v4.server.clone(),
            epg_timeshift: v4.epg_timeshift.clone(),
            epg_request_timeshift: v4.epg_request_timeshift.clone(),
            created_at: v4.created_at,
            exp_date: v4.exp_date,
            max_connections: v4.max_connections,
            status: v4.status,
            output_clusters: ClusterFlags::all(),
            ui_enabled: v4.ui_enabled,
            comment: v4.comment.clone(),
            priority: v4.priority,
            soft_connections: v4.soft_connections,
            soft_priority: v4.soft_priority,
        }
    }

    pub(crate) fn from_v3(v3: &StoredApiUserV3) -> Self { Self::from_v4(&StoredApiUserV4::from_v3(v3)) }

    pub(crate) fn from_v2(v2: &StoredApiUserV2) -> Self { Self::from_v4(&StoredApiUserV4::from_v2(v2)) }

    pub(crate) fn from_v1(v1: &StoredApiUserV1) -> Self { Self::from_v4(&StoredApiUserV4::from_v1(v1)) }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredApiUserV6 {
    pub target: String,
    pub username: String,
    pub password: String,
    pub token: Option<String>,
    pub proxy: ProxyType,
    pub server: Option<String>,
    pub epg_timeshift: Option<String>,
    pub epg_request_timeshift: Option<String>,
    pub created_at: Option<i64>,
    pub exp_date: Option<i64>,
    pub max_connections: Option<u32>,
    pub status: Option<ProxyUserStatus>,
    pub output_clusters: ClusterFlags,
    pub ui_enabled: bool,
    pub comment: Option<String>,
    pub priority: Option<i8>,
    pub soft_connections: Option<u16>,
    pub soft_priority: Option<i8>,
    pub network_access: Option<NetworkAccessDto>,
}

impl StoredApiUserV6 {
    pub(crate) fn from_v5(v5: &StoredApiUserV5) -> Self {
        Self {
            target: v5.target.clone(),
            username: v5.username.clone(),
            password: v5.password.clone(),
            token: v5.token.clone(),
            proxy: v5.proxy,
            server: v5.server.clone(),
            epg_timeshift: v5.epg_timeshift.clone(),
            epg_request_timeshift: v5.epg_request_timeshift.clone(),
            created_at: v5.created_at,
            exp_date: v5.exp_date,
            max_connections: v5.max_connections,
            status: v5.status,
            output_clusters: v5.output_clusters,
            ui_enabled: v5.ui_enabled,
            comment: v5.comment.clone(),
            priority: v5.priority,
            soft_connections: v5.soft_connections,
            soft_priority: v5.soft_priority,
            network_access: None,
        }
    }

    pub(crate) fn from_v4(v4: &StoredApiUserV4) -> Self { Self::from_v5(&StoredApiUserV5::from_v4(v4)) }

    pub(crate) fn from_v3(v3: &StoredApiUserV3) -> Self { Self::from_v5(&StoredApiUserV5::from_v3(v3)) }

    pub(crate) fn from_v2(v2: &StoredApiUserV2) -> Self { Self::from_v5(&StoredApiUserV5::from_v2(v2)) }

    pub(crate) fn from_v1(v1: &StoredApiUserV1) -> Self { Self::from_v5(&StoredApiUserV5::from_v1(v1)) }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredApiUserV7 {
    pub target: String,
    pub username: String,
    pub password: String,
    pub token: Option<String>,
    pub proxy: ProxyType,
    pub server: Option<String>,
    pub epg_timeshift: Option<String>,
    pub epg_request_timeshift: Option<String>,
    pub created_at: Option<i64>,
    pub exp_date: Option<i64>,
    pub max_connections: Option<u32>,
    pub status: Option<ProxyUserStatus>,
    pub output_clusters: ClusterFlags,
    pub ui_enabled: bool,
    pub comment: Option<String>,
    pub priority: Option<i8>,
    pub soft_connections: Option<u16>,
    pub soft_priority: Option<i8>,
    pub network_access: Option<NetworkAccessDto>,
    pub plan: Option<String>,
    pub filter: Option<String>,
}

impl StoredApiUserV7 {
    pub(crate) fn from_v6(v6: &StoredApiUserV6) -> Self {
        Self {
            target: v6.target.clone(),
            username: v6.username.clone(),
            password: v6.password.clone(),
            token: v6.token.clone(),
            proxy: v6.proxy,
            server: v6.server.clone(),
            epg_timeshift: v6.epg_timeshift.clone(),
            epg_request_timeshift: v6.epg_request_timeshift.clone(),
            created_at: v6.created_at,
            exp_date: v6.exp_date,
            max_connections: v6.max_connections,
            status: v6.status,
            output_clusters: v6.output_clusters,
            ui_enabled: v6.ui_enabled,
            comment: v6.comment.clone(),
            priority: v6.priority,
            soft_connections: v6.soft_connections,
            soft_priority: v6.soft_priority,
            network_access: v6.network_access.clone(),
            plan: None,
            filter: None,
        }
    }

    pub(crate) fn from_v5(v5: &StoredApiUserV5) -> Self { Self::from_v6(&StoredApiUserV6::from_v5(v5)) }

    pub(crate) fn from_v4(v4: &StoredApiUserV4) -> Self { Self::from_v6(&StoredApiUserV6::from_v4(v4)) }

    pub(crate) fn from_v3(v3: &StoredApiUserV3) -> Self { Self::from_v6(&StoredApiUserV6::from_v3(v3)) }

    pub(crate) fn from_v2(v2: &StoredApiUserV2) -> Self { Self::from_v6(&StoredApiUserV6::from_v2(v2)) }

    pub(crate) fn from_v1(v1: &StoredApiUserV1) -> Self { Self::from_v6(&StoredApiUserV6::from_v1(v1)) }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredApiUserV8 {
    pub target: String,
    pub username: String,
    pub password: String,
    pub token: Option<String>,
    pub proxy: ProxyType,
    pub server: Option<String>,
    pub epg_timeshift: Option<String>,
    pub epg_request_timeshift: Option<String>,
    pub created_at: Option<i64>,
    pub exp_date: Option<i64>,
    pub max_connections: Option<u32>,
    pub status: Option<ProxyUserStatus>,
    pub output_clusters: ClusterFlags,
    pub ui_enabled: bool,
    pub comment: Option<String>,
    pub priority: Option<i8>,
    pub soft_connections: Option<u16>,
    pub soft_priority: Option<i8>,
    pub network_access: Option<NetworkAccessDto>,
    pub plan: Option<String>,
    pub filter: Option<String>,
    #[serde(with = "crate::user_repository::named_player_features")]
    pub player_features: Option<shared::model::PlayerFeaturesDto>,
    // Trailing slot for the music password. Older 22-field rows decode
    // with None here; see StoredProxyUserCredentials.
    #[serde(default)]
    pub subsonic_password: Option<String>,
    // Trailing slot for the stable music id. Older 23-field rows
    // decode with None here.
    #[serde(default)]
    pub music_id: Option<String>,
    #[serde(default)]
    pub exp_date_from_inputs: bool,
    // Trailing slot for the proxy-by-network rules. Older 25-field rows
    // decode with None here; see StoredProxyUserCredentials.
    #[serde(default)]
    pub proxy_by_network: Option<Vec<ProxyByNetworkDto>>,
}

impl StoredApiUserV8 {
    pub(crate) fn from_v7(v7: StoredApiUserV7) -> Self {
        Self {
            target: v7.target,
            username: v7.username,
            password: v7.password,
            token: v7.token,
            proxy: v7.proxy,
            server: v7.server,
            epg_timeshift: v7.epg_timeshift,
            epg_request_timeshift: v7.epg_request_timeshift,
            created_at: v7.created_at,
            exp_date: v7.exp_date,
            status: v7.status,
            max_connections: v7.max_connections,
            output_clusters: v7.output_clusters,
            ui_enabled: v7.ui_enabled,
            comment: v7.comment,
            priority: v7.priority,
            soft_connections: v7.soft_connections,
            soft_priority: v7.soft_priority,
            network_access: v7.network_access,
            plan: v7.plan,
            filter: v7.filter,
            player_features: None,
            subsonic_password: None,
            music_id: None,
            exp_date_from_inputs: false,
            proxy_by_network: None,
        }
    }

    pub(crate) fn from_v5(v5: &StoredApiUserV5) -> Self { Self::from_v7(StoredApiUserV7::from_v5(v5)) }

    pub(crate) fn from_v4(v4: &StoredApiUserV4) -> Self { Self::from_v7(StoredApiUserV7::from_v4(v4)) }

    pub(crate) fn from_v3(v3: &StoredApiUserV3) -> Self { Self::from_v7(StoredApiUserV7::from_v3(v3)) }

    pub(crate) fn from_v2(v2: &StoredApiUserV2) -> Self { Self::from_v7(StoredApiUserV7::from_v2(v2)) }

    pub(crate) fn from_v1(v1: &StoredApiUserV1) -> Self { Self::from_v7(StoredApiUserV7::from_v1(v1)) }
}

// The persisted credentials and the V8 layout carry the same 26 fields, so a
// recovery snapshot converts without a `MessagePack` round trip.
impl From<&StoredProxyUserCredentials> for StoredApiUserV8 {
    /// Copies all 26 stored fields; both types share the V8 layout.
    fn from(stored: &StoredProxyUserCredentials) -> Self {
        Self {
            target: stored.target.clone(),
            username: stored.username.clone(),
            password: stored.password.clone(),
            token: stored.token.clone(),
            proxy: stored.proxy,
            server: stored.server.clone(),
            epg_timeshift: stored.epg_timeshift.clone(),
            epg_request_timeshift: stored.epg_request_timeshift.clone(),
            created_at: stored.created_at,
            exp_date: stored.exp_date,
            max_connections: stored.max_connections,
            status: stored.status,
            output_clusters: stored.output_clusters,
            ui_enabled: stored.ui_enabled,
            comment: stored.comment.clone(),
            priority: stored.priority,
            soft_connections: stored.soft_connections,
            soft_priority: stored.soft_priority,
            network_access: stored.network_access.clone(),
            plan: stored.plan.clone(),
            filter: stored.filter.clone(),
            player_features: stored.player_features.clone(),
            subsonic_password: stored.subsonic_password.clone(),
            music_id: stored.music_id.clone(),
            exp_date_from_inputs: stored.exp_date_from_inputs,
            proxy_by_network: stored.proxy_by_network.clone(),
        }
    }
}

/// Reads one historical record without guessing which optional string was omitted.
///
/// The former V7 writer skipped empty trailing fields individually. A single
/// surviving string can be either a plan or a filter, so only field-named
/// recovery history can resolve that case automatically.
#[derive(Debug)]
pub(crate) enum UserRecordDecode {
    Complete(StoredApiUserV8),
    Ambiguous { user: StoredApiUserV8, value: String },
}

/// Decodes any historical positional layout, reporting a single unnamed trailing string as ambiguous instead of guessing.
pub(crate) fn classify_user_record(value: Value) -> io::Result<UserRecordDecode> {
    let Value::Array(mut fields) = value else {
        return Err(invalid("stored user record is not a positional array"));
    };
    match fields.len() {
        13 => {
            return decode_record(Value::Array(fields))
                .map(|user| UserRecordDecode::Complete(StoredApiUserV8::from_v1(&user)))
        }
        14 => {
            return decode_record(Value::Array(fields))
                .map(|user| UserRecordDecode::Complete(StoredApiUserV8::from_v2(&user)))
        }
        15 => {
            return decode_record(Value::Array(fields))
                .map(|user| UserRecordDecode::Complete(StoredApiUserV8::from_v3(&user)))
        }
        17 => {
            return decode_record(Value::Array(fields))
                .map(|user| UserRecordDecode::Complete(StoredApiUserV8::from_v4(&user)))
        }
        18..=20 => {}
        21 => {
            return decode_record(Value::Array(fields))
                .map(|user: StoredApiUserV7| UserRecordDecode::Complete(StoredApiUserV8::from_v7(user)))
        }
        22..=26 => return decode_record(Value::Array(fields)).map(UserRecordDecode::Complete),
        _ => return Err(invalid("stored user record has an unsupported field count")),
    }
    let trailing = fields.split_off(18);
    let base: StoredApiUserV5 = decode_record(Value::Array(fields))?;
    let mut user = StoredApiUserV8::from_v5(&base);
    match trailing.as_slice() {
        [] | [Value::Null] => {}
        [Value::String(value)] => {
            return Ok(UserRecordDecode::Ambiguous { user, value: value.clone() });
        }
        [network] => user.network_access = Some(decode_record(network.clone())?),
        [Value::String(plan), Value::String(filter)] => {
            user.plan = Some(plan.clone());
            user.filter = Some(filter.clone());
        }
        [network, Value::String(value)] if !network.is_null() => {
            user.network_access = Some(decode_record(network.clone())?);
            return Ok(UserRecordDecode::Ambiguous { user, value: value.clone() });
        }
        _ => return Err(invalid("stored user record has an invalid compact V7 layout")),
    }
    Ok(UserRecordDecode::Complete(user))
}

/// Decodes a stored record into V8, failing on an ambiguous compact layout.
pub(crate) fn decode_user_record(value: Value) -> io::Result<StoredApiUserV8> {
    match classify_user_record(value)? {
        UserRecordDecode::Complete(user) => Ok(user),
        UserRecordDecode::Ambiguous { .. } => Err(ambiguous_user_record()),
    }
}

/// Deserializes one stored value without echoing field contents, which may hold credentials, into the error.
fn decode_record<T: serde::de::DeserializeOwned>(value: Value) -> io::Result<T> {
    // Serde errors can quote a value; database credentials must never enter logs.
    serde_json::from_value(value).map_err(|_| invalid("stored user record contains an invalid field"))
}

/// Error for a compact record whose single trailing string cannot be assigned to `plan` or `filter`.
fn ambiguous_user_record() -> io::Error {
    invalid(
        "ambiguous compact V7 user record: the remaining string may be either plan or filter; \
         restore matching api_user_recovery history or recover an explicitly field-named user record; \
         the original user database has not been replaced",
    )
}

/// The normalized, field-named recovery record.
///
/// Every legacy layout converges here before anything is written. Unlike the
/// positional `StoredApiUserV*` types, this is encoded by name, so a later
/// change to the current credential shape is a migration step rather than a
/// reinterpretation of stored bytes.
///
/// Secrets live here because the record has to be able to recreate a working
/// user. They must never reach a log, a report, a diff or a fixture; the
/// fixtures use obviously fake values for that reason.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ApiUserRecovery {
    pub target: String,
    pub username: String,
    pub password: String,
    pub token: Option<String>,
    pub proxy: ProxyType,
    pub server: Option<String>,
    pub epg_timeshift: Option<String>,
    pub epg_request_timeshift: Option<String>,
    pub created_at: Option<i64>,
    pub exp_date: Option<i64>,
    pub max_connections: Option<u32>,
    pub status: Option<ProxyUserStatus>,
    pub output_clusters: ClusterFlags,
    pub ui_enabled: bool,
    pub comment: Option<String>,
    pub priority: Option<i8>,
    pub soft_connections: Option<u16>,
    pub soft_priority: Option<i8>,
    pub network_access: Option<NetworkAccessDto>,
    pub plan: Option<String>,
    pub filter: Option<String>,
    #[serde(default)]
    pub player_features: Option<shared::model::PlayerFeaturesDto>,
    #[serde(default)]
    pub subsonic_password: Option<String>,
    #[serde(default)]
    pub music_id: Option<String>,
    #[serde(default)]
    pub exp_date_from_inputs: bool,
    #[serde(default)]
    pub proxy_by_network: Option<Vec<ProxyByNetworkDto>>,
}

impl From<&StoredApiUserV8> for ApiUserRecovery {
    fn from(v8: &StoredApiUserV8) -> Self {
        Self {
            target: v8.target.clone(),
            username: v8.username.clone(),
            password: v8.password.clone(),
            token: v8.token.clone(),
            proxy: v8.proxy,
            server: v8.server.clone(),
            epg_timeshift: v8.epg_timeshift.clone(),
            epg_request_timeshift: v8.epg_request_timeshift.clone(),
            created_at: v8.created_at,
            exp_date: v8.exp_date,
            max_connections: v8.max_connections,
            status: v8.status,
            output_clusters: v8.output_clusters,
            ui_enabled: v8.ui_enabled,
            comment: v8.comment.clone(),
            priority: v8.priority,
            soft_connections: v8.soft_connections,
            soft_priority: v8.soft_priority,
            network_access: v8.network_access.clone(),
            plan: v8.plan.clone(),
            filter: v8.filter.clone(),
            player_features: v8.player_features.clone(),
            subsonic_password: v8.subsonic_password.clone(),
            music_id: v8.music_id.clone(),
            exp_date_from_inputs: v8.exp_date_from_inputs,
            proxy_by_network: v8.proxy_by_network.clone(),
        }
    }
}

impl From<&ApiUserRecovery> for StoredApiUserV8 {
    fn from(recovery: &ApiUserRecovery) -> Self {
        Self {
            target: recovery.target.clone(),
            username: recovery.username.clone(),
            password: recovery.password.clone(),
            token: recovery.token.clone(),
            proxy: recovery.proxy,
            server: recovery.server.clone(),
            epg_timeshift: recovery.epg_timeshift.clone(),
            epg_request_timeshift: recovery.epg_request_timeshift.clone(),
            created_at: recovery.created_at,
            exp_date: recovery.exp_date,
            max_connections: recovery.max_connections,
            status: recovery.status,
            output_clusters: recovery.output_clusters,
            ui_enabled: recovery.ui_enabled,
            comment: recovery.comment.clone(),
            priority: recovery.priority,
            soft_connections: recovery.soft_connections,
            soft_priority: recovery.soft_priority,
            network_access: recovery.network_access.clone(),
            plan: recovery.plan.clone(),
            filter: recovery.filter.clone(),
            player_features: recovery.player_features.clone(),
            subsonic_password: recovery.subsonic_password.clone(),
            music_id: recovery.music_id.clone(),
            exp_date_from_inputs: recovery.exp_date_from_inputs,
            proxy_by_network: recovery.proxy_by_network.clone(),
        }
    }
}

impl From<&StoredApiUserV7> for ApiUserRecovery {
    fn from(v7: &StoredApiUserV7) -> Self {
        Self {
            target: v7.target.clone(),
            username: v7.username.clone(),
            password: v7.password.clone(),
            token: v7.token.clone(),
            proxy: v7.proxy,
            server: v7.server.clone(),
            epg_timeshift: v7.epg_timeshift.clone(),
            epg_request_timeshift: v7.epg_request_timeshift.clone(),
            created_at: v7.created_at,
            exp_date: v7.exp_date,
            max_connections: v7.max_connections,
            status: v7.status,
            output_clusters: v7.output_clusters,
            ui_enabled: v7.ui_enabled,
            comment: v7.comment.clone(),
            priority: v7.priority,
            soft_connections: v7.soft_connections,
            soft_priority: v7.soft_priority,
            network_access: v7.network_access.clone(),
            plan: v7.plan.clone(),
            filter: v7.filter.clone(),
            player_features: None,
            subsonic_password: None,
            music_id: None,
            exp_date_from_inputs: false,
            proxy_by_network: None,
        }
    }
}

impl From<&StoredProxyUserCredentials> for ApiUserRecovery {
    fn from(stored: &StoredProxyUserCredentials) -> Self {
        Self {
            target: stored.target.clone(),
            username: stored.username.clone(),
            password: stored.password.clone(),
            token: stored.token.clone(),
            proxy: stored.proxy,
            server: stored.server.clone(),
            epg_timeshift: stored.epg_timeshift.clone(),
            epg_request_timeshift: stored.epg_request_timeshift.clone(),
            created_at: stored.created_at,
            exp_date: stored.exp_date,
            max_connections: stored.max_connections,
            status: stored.status,
            output_clusters: stored.output_clusters,
            ui_enabled: stored.ui_enabled,
            comment: stored.comment.clone(),
            priority: stored.priority,
            soft_connections: stored.soft_connections,
            soft_priority: stored.soft_priority,
            network_access: stored.network_access.clone(),
            plan: stored.plan.clone(),
            filter: stored.filter.clone(),
            player_features: stored.player_features.clone(),
            subsonic_password: stored.subsonic_password.clone(),
            music_id: stored.music_id.clone(),
            exp_date_from_inputs: stored.exp_date_from_inputs,
            proxy_by_network: stored.proxy_by_network.clone(),
        }
    }
}

impl From<&ApiUserRecovery> for StoredProxyUserCredentials {
    fn from(recovery: &ApiUserRecovery) -> Self {
        Self {
            target: recovery.target.clone(),
            username: recovery.username.clone(),
            password: recovery.password.clone(),
            token: recovery.token.clone(),
            proxy: recovery.proxy,
            server: recovery.server.clone(),
            epg_timeshift: recovery.epg_timeshift.clone(),
            epg_request_timeshift: recovery.epg_request_timeshift.clone(),
            created_at: recovery.created_at,
            exp_date: recovery.exp_date,
            max_connections: recovery.max_connections,
            status: recovery.status,
            output_clusters: recovery.output_clusters,
            ui_enabled: recovery.ui_enabled,
            comment: recovery.comment.clone(),
            priority: recovery.priority,
            soft_connections: recovery.soft_connections,
            soft_priority: recovery.soft_priority,
            network_access: recovery.network_access.clone(),
            plan: recovery.plan.clone(),
            filter: recovery.filter.clone(),
            player_features: recovery.player_features.clone(),
            subsonic_password: recovery.subsonic_password.clone(),
            music_id: recovery.music_id.clone(),
            exp_date_from_inputs: recovery.exp_date_from_inputs,
            proxy_by_network: recovery.proxy_by_network.clone(),
        }
    }
}

/// Version 1 of the normalized User API recovery schema.
///
/// The legacy `V1`..`V7` numbering is a different axis entirely: those are
/// positional layouts that predate recovery. This version counts changes to
/// the *named* record, and starts at 1 no matter which legacy layout the
/// data arrived as.
pub(crate) struct ApiUserRecoverySchema;

impl RecoverySchema<String, StoredProxyUserCredentials> for ApiUserRecoverySchema {
    const NAME: &'static str = "api_user";
    const CURRENT_VERSION: u32 = 1;

    fn encode_key(&self, key: &String) -> io::Result<Value> { Ok(Value::String(key.clone())) }

    fn migrate_key_one(&self, from: u32, _key: Value) -> io::Result<Value> {
        Err(invalid(format!("no api user key migration from version {from}")))
    }

    fn decode_current_key(&self, key: Value) -> io::Result<String> {
        key.as_str().map(str::to_owned).ok_or_else(|| invalid("api user key is not a string"))
    }

    fn encode_current(&self, value: &StoredProxyUserCredentials) -> io::Result<Value> {
        serde_json::to_value(ApiUserRecovery::from(value)).map_err(|error| invalid(error.to_string()))
    }

    fn migrate_one(&self, from: u32, _value: Value) -> io::Result<Value> {
        Err(invalid(format!("no api user value migration from version {from}")))
    }

    fn decode_current(&self, value: Value) -> io::Result<StoredProxyUserCredentials> {
        let recovery: ApiUserRecovery =
            serde_json::from_value(value).map_err(|_| invalid("api user recovery record contains an invalid field"))?;
        Ok(StoredProxyUserCredentials::from(&recovery))
    }
}

fn invalid(message: impl Into<String>) -> io::Error { io::Error::new(io::ErrorKind::InvalidData, message.into()) }

type Journal = BPlusTreeRecoveryJournal<String, StoredProxyUserCredentials, ApiUserRecoverySchema>;

/// The User API database, with a recovery history beside it.
///
/// Every mutation goes through here rather than through `BPlusTree::store`,
/// so a change to the credential shape becomes a migration on restore
/// instead of an unreadable file.
pub(crate) struct ApiUserRepository {
    journal: Journal,
}

impl ApiUserRepository {
    /// Reads the verified history snapshot bound to this database without changing any file.
    pub(crate) fn read_verified_history(
        db_path: &Path,
        recovery_root: &Path,
    ) -> io::Result<(
        tuliprox_btree::RecoveryVerificationReport,
        std::collections::BTreeMap<String, StoredProxyUserCredentials>,
    )> {
        let paths =
            RecoveryPaths { database: db_path.to_path_buf(), directory: recovery_root.join("api_user_recovery") };
        Journal::read_rebuild_history(&paths, &ApiUserRecoverySchema)
    }

    /// Checks that verified history bound to this database exists and covers its revision, without changing any file.
    pub(crate) fn verify_history(
        db_path: &Path,
        recovery_root: &Path,
    ) -> io::Result<tuliprox_btree::RecoveryVerificationReport> {
        let paths =
            RecoveryPaths { database: db_path.to_path_buf(), directory: recovery_root.join("api_user_recovery") };
        Journal::verify_rebuild_history(&paths, &ApiUserRecoverySchema)
    }

    /// Restores named fields only from verified history bound to this database.
    pub(crate) fn rebuild_from_history(db_path: &Path, recovery_root: &Path) -> io::Result<RecoveryOpenReport> {
        let paths =
            RecoveryPaths { database: db_path.to_path_buf(), directory: recovery_root.join("api_user_recovery") };
        Journal::rebuild_from_history(paths, ApiUserRecoverySchema, RecoveryPolicy::default())
    }

    /// Rebuilds from history while the caller already holds the exclusive maintenance lease.
    pub(crate) fn rebuild_with_maintenance(
        db_path: &Path,
        recovery_root: &Path,
        maintenance: &tuliprox_btree::RecoveryMaintenanceGuard,
    ) -> io::Result<RecoveryOpenReport> {
        let paths =
            RecoveryPaths { database: db_path.to_path_buf(), directory: recovery_root.join("api_user_recovery") };
        Journal::rebuild_from_history_with_maintenance(
            paths,
            ApiUserRecoverySchema,
            RecoveryPolicy::default(),
            maintenance,
        )
    }

    pub(crate) fn open(db_path: &Path, recovery_root: &Path) -> io::Result<(Self, RecoveryOpenReport)> {
        let paths =
            RecoveryPaths { database: db_path.to_path_buf(), directory: recovery_root.join("api_user_recovery") };
        let (journal, report) = Journal::open(paths, ApiUserRecoverySchema, RecoveryPolicy::default())?;
        Ok((Self { journal }, report))
    }

    pub(crate) fn load(&mut self) -> io::Result<Vec<(String, StoredProxyUserCredentials)>> { self.journal.entries() }

    /// Replace the stored set in one batch.
    ///
    /// The whole set is rewritten rather than diffed: the callers above
    /// rebuild the user list from configuration, so a diff would have to
    /// reconstruct an intent the caller never expressed.
    pub(crate) fn commit(&mut self, users: Vec<(String, StoredProxyUserCredentials)>) -> io::Result<()> {
        let existing = self.journal.entries()?;
        let incoming: std::collections::BTreeSet<String> = users.iter().map(|(name, _)| name.clone()).collect();
        let mut operations = Vec::new();
        for (name, _) in existing {
            if !incoming.contains(&name) {
                operations.push(RecoveryOperation::Delete(name));
            }
        }
        for (name, user) in users {
            operations.push(RecoveryOperation::Upsert(name, user));
        }
        let _ = self.journal.apply_batch(RecoveryBatch::new(operations))?;
        // The batch is durable from here on; a failed checkpoint is
        // maintenance and must not report the committed write as failed.
        if let Err(error) = self.journal.checkpoint_if_needed() {
            log::error!("API user recovery checkpoint failed after a committed write: {error}");
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn inject_fault(&mut self, point: Option<tuliprox_btree::RecoveryFaultPoint>) {
        self.journal.inject_fault(point);
    }
}

#[cfg(test)]
pub(crate) mod test_fixtures {
    use serde::{Deserialize, Serialize};
    use shared::model::{ClusterFlags, ProxyType, ProxyUserStatus};

    /// The writer that shipped before this fix skipped each empty trailing
    /// optional field, so a record with only `plan` set ends in a bare string.
    #[derive(Clone, Serialize, Deserialize)]
    pub(crate) struct CompactUserRecord {
        pub(crate) target: String,
        pub(crate) username: String,
        pub(crate) password: String,
        pub(crate) token: Option<String>,
        pub(crate) proxy: ProxyType,
        pub(crate) server: Option<String>,
        pub(crate) epg_timeshift: Option<String>,
        pub(crate) epg_request_timeshift: Option<String>,
        pub(crate) created_at: Option<i64>,
        pub(crate) exp_date: Option<i64>,
        pub(crate) max_connections: Option<u32>,
        pub(crate) status: ProxyUserStatus,
        pub(crate) output_clusters: ClusterFlags,
        pub(crate) ui_enabled: bool,
        pub(crate) comment: Option<String>,
        pub(crate) priority: Option<i8>,
        pub(crate) soft_connections: Option<u16>,
        pub(crate) soft_priority: Option<i8>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub(crate) network_access: Option<shared::model::NetworkAccessDto>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub(crate) plan: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub(crate) filter: Option<String>,
    }

    pub(crate) fn compact_user(username: &str, plan: Option<&str>, filter: Option<&str>) -> CompactUserRecord {
        CompactUserRecord {
            target: "channels".to_string(),
            username: username.to_string(),
            password: "not-a-real-password".to_string(),
            token: None,
            proxy: ProxyType::Reverse(None),
            server: None,
            epg_timeshift: None,
            epg_request_timeshift: None,
            created_at: None,
            exp_date: None,
            max_connections: None,
            status: ProxyUserStatus::Active,
            output_clusters: ClusterFlags::all(),
            ui_enabled: true,
            comment: None,
            priority: None,
            soft_connections: None,
            soft_priority: None,
            network_access: None,
            plan: plan.map(str::to_string),
            filter: filter.map(str::to_string),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        classify_user_record, ApiUserRecovery, StoredApiUserV1, StoredApiUserV2, StoredApiUserV3, StoredApiUserV4,
        StoredApiUserV5, StoredApiUserV7, StoredApiUserV8, UserRecordDecode, SUPPORTED_CONTAINER_VERSIONS,
        SUPPORTED_VALUE_VERSIONS,
    };
    use serde_json::Value;
    use shared::model::{
        ClusterFlags, NetworkAccessDto, PlayerFeaturesDto, PlayerRecordingLevel, ProxyByNetworkDto, ProxyType,
    };

    fn user_to_value_array<T: serde::Serialize>(user: &T) -> Vec<Value> {
        let bytes = rmp_serde::to_vec(user).expect("serialize with rmp_serde");
        let val: Value = rmp_serde::from_slice(&bytes).expect("deserialize into Value");
        val.as_array().expect("value is an array").clone()
    }

    /// Obviously fake. A fixture that looks like a real credential invites
    /// someone to paste it somewhere real.
    fn v1() -> StoredApiUserV1 {
        StoredApiUserV1 {
            target: "target-a".to_string(),
            username: "fixture-user".to_string(),
            password: "not-a-real-password".to_string(),
            token: Some("not-a-real-token".to_string()),
            proxy: ProxyType::Reverse(None),
            server: Some("default".to_string()),
            epg_timeshift: Some("+1".to_string()),
            created_at: Some(1_700_000_000),
            exp_date: Some(1_800_000_000),
            max_connections: Some(3),
            status: None,
            ui_enabled: true,
            comment: Some("fixture".to_string()),
        }
    }

    fn v2() -> StoredApiUserV2 {
        let v1 = v1();
        StoredApiUserV2 {
            target: v1.target,
            username: v1.username,
            password: v1.password,
            token: v1.token,
            proxy: v1.proxy,
            server: v1.server,
            epg_timeshift: v1.epg_timeshift,
            epg_request_timeshift: Some("+2".to_string()),
            created_at: v1.created_at,
            exp_date: v1.exp_date,
            max_connections: v1.max_connections,
            status: v1.status,
            ui_enabled: v1.ui_enabled,
            comment: v1.comment,
        }
    }

    #[test]
    fn the_supported_matrix_is_twenty_four_cases() {
        // Container version and value version are independent axes: any
        // container can hold any value layout, so the importer has to cover
        // the product, not the diagonal.
        assert_eq!(SUPPORTED_CONTAINER_VERSIONS.len() * SUPPORTED_VALUE_VERSIONS.len(), 24);
    }

    #[test]
    fn value_versions_are_tried_newest_first() {
        // Several older layouts are prefixes of newer ones. Trying oldest
        // first would match a newer record as an older one and silently drop
        // its trailing fields.
        let mut descending = SUPPORTED_VALUE_VERSIONS;
        descending.sort_unstable_by(|left, right| right.cmp(left));
        assert_eq!(SUPPORTED_VALUE_VERSIONS, descending);
    }

    #[test]
    fn the_oldest_layout_climbs_to_the_newest_without_losing_a_field() {
        let v1 = v1();
        let v8 = StoredApiUserV8::from_v1(&v1);

        assert_eq!(v8.target, v1.target);
        assert_eq!(v8.username, v1.username);
        assert_eq!(v8.password, v1.password);
        assert_eq!(v8.token, v1.token);
        assert_eq!(v8.epg_timeshift, v1.epg_timeshift);
        assert_eq!(v8.created_at, v1.created_at);
        assert_eq!(v8.exp_date, v1.exp_date);
        assert_eq!(v8.max_connections, v1.max_connections);
        assert_eq!(v8.ui_enabled, v1.ui_enabled);
        assert_eq!(v8.comment, v1.comment);
        // Fields V1 never had take the documented defaults rather than
        // anything derived from the user.
        assert_eq!(v8.output_clusters, ClusterFlags::all());
        assert_eq!(v8.plan, None);
        assert_eq!(v8.filter, None);
        assert_eq!(v8.player_features, None);
    }

    #[test]
    fn the_normalized_record_is_encoded_by_name() {
        // This is the whole reason it exists beside the positional layouts:
        // a later change to the credential shape must be a migration, not a
        // reinterpretation of bytes.
        let recovery = ApiUserRecovery::from(&StoredApiUserV8::from_v1(&v1()));
        let encoded = serde_json::to_string(&recovery).expect("serialize");

        for field in ["\"target\"", "\"username\"", "\"proxy\"", "\"output_clusters\"", "\"ui_enabled\""] {
            assert!(encoded.contains(field), "{field} is missing from {encoded}");
        }
    }

    #[test]
    fn the_normalized_record_round_trips() {
        let recovery = ApiUserRecovery::from(&StoredApiUserV8::from_v1(&v1()));
        let encoded = serde_json::to_string(&recovery).expect("serialize");
        let decoded: ApiUserRecovery = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, recovery);
    }

    fn complete_user_record(fields: Vec<Value>) -> StoredApiUserV8 {
        match classify_user_record(Value::Array(fields)) {
            Ok(UserRecordDecode::Complete(user)) => user,
            other => panic!("expected Complete, got {other:?}"),
        }
    }

    #[test]
    fn classify_user_record_complete_layouts() {
        let v1_record = v1();
        let v2_record = v2();
        let v3_record = StoredApiUserV3::from_v2(&v2_record);
        let v4_record = StoredApiUserV4::from_v3(&v3_record);
        let v5_record = StoredApiUserV5::from_v4(&v4_record);

        let network_dto = NetworkAccessDto { allowed_countries: Some(vec!["DE".to_string()]), allowed_networks: None };
        let mut v7_record = StoredApiUserV7::from_v5(&v5_record);
        v7_record.network_access = Some(network_dto.clone());
        v7_record.plan = Some("gold".to_string());
        v7_record.filter = Some("Group ~ \"DE.*\"".to_string());

        let features_dto = PlayerFeaturesDto {
            source_switch: Some(true),
            joinable_streams: Some(true),
            recording: Some(PlayerRecordingLevel::Private),
            recording_quota: Some(shared::model::ByteSize::new("10GB")),
            max_concurrent_recordings: Some(1),
            free_shared_joins: Some(true),
            max_free_shared_joins: Some(1),
            ..Default::default()
        };
        let mut v8_record = StoredApiUserV8::from_v7(v7_record.clone());
        v8_record.player_features = Some(features_dto.clone());
        v8_record.subsonic_password = Some("not-a-real-music-password".to_string());
        v8_record.music_id = Some("music-id-1".to_string());

        let arr_13 = user_to_value_array(&v1_record);
        let arr_14 = user_to_value_array(&v2_record);
        let arr_15 = user_to_value_array(&v3_record);
        let arr_17 = user_to_value_array(&v4_record);
        let arr_21 = user_to_value_array(&v7_record);
        v8_record.exp_date_from_inputs = true;
        v8_record.proxy_by_network =
            Some(vec![ProxyByNetworkDto { networks: vec!["192.168.0.0/16".to_string()], proxy: ProxyType::Redirect }]);
        let arr_26 = user_to_value_array(&v8_record);
        let mut arr_25 = arr_26.clone();
        arr_25.pop();
        let mut arr_24 = arr_25.clone();
        arr_24.pop();
        let mut arr_23 = arr_24.clone();
        arr_23.pop();
        let mut arr_22 = arr_23.clone();
        arr_22.pop();

        assert_eq!(arr_13.len(), 13);
        assert_eq!(arr_14.len(), 14);
        assert_eq!(arr_15.len(), 15);
        assert_eq!(arr_17.len(), 17);
        assert_eq!(arr_21.len(), 21);
        assert_eq!(arr_22.len(), 22);
        assert_eq!(arr_23.len(), 23);
        assert_eq!(arr_24.len(), 24);
        assert_eq!(arr_25.len(), 25);
        assert_eq!(arr_26.len(), 26);

        assert!(matches!(classify_user_record(Value::Array(arr_13)), Ok(UserRecordDecode::Complete(_))));
        assert!(matches!(classify_user_record(Value::Array(arr_14)), Ok(UserRecordDecode::Complete(_))));
        assert!(matches!(classify_user_record(Value::Array(arr_15)), Ok(UserRecordDecode::Complete(_))));
        assert!(matches!(classify_user_record(Value::Array(arr_17)), Ok(UserRecordDecode::Complete(_))));
        let user = complete_user_record(arr_21);
        assert_eq!(user.network_access, Some(network_dto.clone()));
        assert_eq!(user.plan.as_deref(), Some("gold"));
        assert_eq!(user.filter.as_deref(), Some("Group ~ \"DE.*\""));
        assert_eq!(user.player_features, None);

        let rules =
            Some(vec![ProxyByNetworkDto { networks: vec!["192.168.0.0/16".to_string()], proxy: ProxyType::Redirect }]);
        for (fields, expect_rules) in [(arr_26, rules), (arr_25, None)] {
            let user = complete_user_record(fields);
            assert_eq!(user.music_id.as_deref(), Some("music-id-1"));
            assert!(user.exp_date_from_inputs);
            assert_eq!(user.proxy_by_network, expect_rules, "trailing rules slot");
        }

        let user = complete_user_record(arr_24);
        assert_eq!(user.network_access, Some(network_dto.clone()));
        assert_eq!(user.plan.as_deref(), Some("gold"));
        assert_eq!(user.filter.as_deref(), Some("Group ~ \"DE.*\""));
        assert_eq!(user.player_features, Some(features_dto.clone()));
        assert_eq!(user.subsonic_password.as_deref(), Some("not-a-real-music-password"));
        assert_eq!(user.music_id.as_deref(), Some("music-id-1"));
        assert!(!user.exp_date_from_inputs, "24-field rows decode without the switch");

        let user = complete_user_record(arr_23);
        assert_eq!(user.player_features, Some(features_dto.clone()));
        assert_eq!(user.subsonic_password.as_deref(), Some("not-a-real-music-password"));
        assert_eq!(user.music_id, None, "23-field rows decode without a music id");

        let user = complete_user_record(arr_22);
        assert_eq!(user.network_access, Some(network_dto));
        assert_eq!(user.plan.as_deref(), Some("gold"));
        assert_eq!(user.filter.as_deref(), Some("Group ~ \"DE.*\""));
        assert_eq!(user.player_features, Some(features_dto));
        assert_eq!(user.subsonic_password, None);
        assert_eq!(user.music_id, None);
    }

    #[test]
    fn classify_user_record_compact_variants() {
        let v5_record = StoredApiUserV5::from_v4(&StoredApiUserV4::from_v3(&StoredApiUserV3::from_v2(&v2())));
        let arr_18_base = user_to_value_array(&v5_record);
        assert_eq!(arr_18_base.len(), 18);

        // 18 fields (no trailing) -> Complete with network/plan/filter None
        match classify_user_record(Value::Array(arr_18_base.clone())) {
            Ok(UserRecordDecode::Complete(user)) => {
                assert_eq!(user.network_access, None);
                assert_eq!(user.plan, None);
                assert_eq!(user.filter, None);
            }
            other => panic!("expected Complete for 18 fields, got {other:?}"),
        }

        // 19 fields [Null] -> Complete
        let mut arr_19_null = arr_18_base.clone();
        arr_19_null.push(Value::Null);
        match classify_user_record(Value::Array(arr_19_null)) {
            Ok(UserRecordDecode::Complete(user)) => {
                assert_eq!(user.network_access, None);
                assert_eq!(user.plan, None);
                assert_eq!(user.filter, None);
            }
            other => panic!("expected Complete for 19 fields [Null], got {other:?}"),
        }

        // 19 fields [String] -> Ambiguous with that value
        let mut arr_19_string = arr_18_base.clone();
        arr_19_string.push(Value::String("ambiguous-string".to_string()));
        match classify_user_record(Value::Array(arr_19_string)) {
            Ok(UserRecordDecode::Ambiguous { user, value }) => {
                assert_eq!(value, "ambiguous-string");
                assert_eq!(user.network_access, None);
                assert_eq!(user.plan, None);
                assert_eq!(user.filter, None);
            }
            other => panic!("expected Ambiguous for 19 fields [String], got {other:?}"),
        }

        // 19 fields [network object] -> Complete with network_access set
        let network_dto = NetworkAccessDto { allowed_countries: Some(vec!["DE".to_string()]), allowed_networks: None };
        let network_value = serde_json::to_value(&network_dto).expect("network dto to value");
        let mut arr_19_network = arr_18_base.clone();
        arr_19_network.push(network_value.clone());
        match classify_user_record(Value::Array(arr_19_network)) {
            Ok(UserRecordDecode::Complete(user)) => {
                assert_eq!(user.network_access, Some(network_dto.clone()));
                assert_eq!(user.plan, None);
                assert_eq!(user.filter, None);
            }
            other => panic!("expected Complete for 19 fields [network object], got {other:?}"),
        }

        // 20 fields [String, String] -> Complete with plan and filter
        let mut arr_20_strings = arr_18_base.clone();
        arr_20_strings.push(Value::String("plan-only".to_string()));
        arr_20_strings.push(Value::String("filter-only".to_string()));
        match classify_user_record(Value::Array(arr_20_strings)) {
            Ok(UserRecordDecode::Complete(user)) => {
                assert_eq!(user.network_access, None);
                assert_eq!(user.plan.as_deref(), Some("plan-only"));
                assert_eq!(user.filter.as_deref(), Some("filter-only"));
            }
            other => panic!("expected Complete for 20 fields [String, String], got {other:?}"),
        }

        // 20 fields [network, String] -> Ambiguous with network_access set
        let mut arr_20_network_string = arr_18_base;
        arr_20_network_string.push(network_value);
        arr_20_network_string.push(Value::String("ambiguous-trailing".to_string()));
        match classify_user_record(Value::Array(arr_20_network_string)) {
            Ok(UserRecordDecode::Ambiguous { user, value }) => {
                assert_eq!(value, "ambiguous-trailing");
                assert_eq!(user.network_access, Some(network_dto));
                assert_eq!(user.plan, None);
                assert_eq!(user.filter, None);
            }
            other => panic!("expected Ambiguous for 20 fields [network, String], got {other:?}"),
        }
    }

    #[test]
    fn classify_user_record_error_cases_and_secrets() {
        let v1_record = v1();
        let password = v1_record.password.clone();
        let v5_record = StoredApiUserV5::from_v4(&StoredApiUserV4::from_v3(&StoredApiUserV3::from_v2(&v2())));
        let arr_18_base = user_to_value_array(&v5_record);

        // 20 fields [Null, String] -> Err
        let mut arr_20_null_string = arr_18_base.clone();
        arr_20_null_string.push(Value::Null);
        arr_20_null_string.push(Value::String("trailing".to_string()));
        let err =
            classify_user_record(Value::Array(arr_20_null_string)).expect_err("20 fields [Null, String] must fail");
        assert!(!err.to_string().contains(&password), "error message leaked password: {err}");

        // Unsupported counts (12, 16, 27) -> Err
        for count in [12, 16, 27] {
            let mut fields = arr_18_base.clone();
            fields.resize(count, Value::Null);
            let err = classify_user_record(Value::Array(fields)).expect_err("unsupported count must fail");
            assert!(!err.to_string().contains(&password), "error message leaked password: {err}");
        }

        // Non-array -> Err
        let non_arrays = [
            Value::String("not-an-array".to_string()),
            Value::Null,
            Value::Bool(false),
            Value::Number(42.into()),
            serde_json::json!({"target": "channels"}),
        ];
        for non_arr in non_arrays {
            let err = classify_user_record(non_arr).expect_err("non-array must fail");
            assert!(!err.to_string().contains(&password), "error message leaked password: {err}");
        }
    }
}

/// The full container x value matrix.
///
/// Container version and value layout are independent, so reading a stored
/// user database means getting both right. These tests write each of the 21
/// combinations the way the version that produced it would have, then run the
/// real importer over it.
#[cfg(test)]
mod matrix {
    use super::{
        StoredApiUserV1, StoredApiUserV2, StoredApiUserV3, StoredApiUserV4, StoredApiUserV5, StoredApiUserV6,
        StoredApiUserV7, StoredApiUserV8, SUPPORTED_CONTAINER_VERSIONS, SUPPORTED_VALUE_VERSIONS,
    };
    use crate::{startup_migration, storage_const};
    use serde::Serialize;
    use shared::model::{ClusterFlags, ProxyType, ProxyUserStatus};
    use std::{
        fs::OpenOptions,
        io::{self, Seek, SeekFrom, Write},
        path::{Path, PathBuf},
    };
    use tempfile::tempdir;

    const FIXTURE_KEY: &str = "fixture-user";

    /// Obviously fake, and deliberately so: a fixture that looks like a real
    /// credential invites someone to paste it somewhere real.
    fn v1() -> StoredApiUserV1 {
        StoredApiUserV1 {
            target: "target-a".to_string(),
            username: FIXTURE_KEY.to_string(),
            password: "not-a-real-password".to_string(),
            token: Some("not-a-real-token".to_string()),
            proxy: ProxyType::Reverse(None),
            server: Some("default".to_string()),
            epg_timeshift: Some("+1".to_string()),
            created_at: Some(1_700_000_000),
            exp_date: Some(1_800_000_000),
            max_connections: Some(3),
            status: Some(ProxyUserStatus::Active),
            ui_enabled: true,
            comment: Some("fixture".to_string()),
        }
    }

    fn v2() -> StoredApiUserV2 {
        let v1 = v1();
        StoredApiUserV2 {
            target: v1.target,
            username: v1.username,
            password: v1.password,
            token: v1.token,
            proxy: v1.proxy,
            server: v1.server,
            epg_timeshift: v1.epg_timeshift,
            epg_request_timeshift: Some("+2".to_string()),
            created_at: v1.created_at,
            exp_date: v1.exp_date,
            max_connections: v1.max_connections,
            status: v1.status,
            ui_enabled: v1.ui_enabled,
            comment: v1.comment,
        }
    }

    /// Each layout carries a distinctive value in the field *it* introduced.
    ///
    /// Without this the fixtures would be indistinguishable: building every
    /// version from V2 leaves each newer field at `None`, so misreading a V6
    /// record as V5 would still satisfy every assertion.
    const FIXTURE_PRIORITY: i8 = 5;
    const FIXTURE_SOFT_CONNECTIONS: u16 = 7;
    const FIXTURE_SOFT_PRIORITY: i8 = -3;
    const FIXTURE_PLAN: &str = "fixture-plan";
    const FIXTURE_FILTER: &str = "fixture-filter";

    fn fixture_clusters() -> ClusterFlags { ClusterFlags::Live | ClusterFlags::Series }

    fn fixture_network_access() -> shared::model::NetworkAccessDto {
        shared::model::NetworkAccessDto { allowed_countries: Some(vec!["DE".to_string()]), allowed_networks: None }
    }

    fn v3() -> StoredApiUserV3 {
        StoredApiUserV3 { priority: Some(FIXTURE_PRIORITY), ..StoredApiUserV3::from_v2(&v2()) }
    }

    fn v4() -> StoredApiUserV4 {
        StoredApiUserV4 {
            soft_connections: Some(FIXTURE_SOFT_CONNECTIONS),
            soft_priority: Some(FIXTURE_SOFT_PRIORITY),
            ..StoredApiUserV4::from_v3(&v3())
        }
    }

    fn v5() -> StoredApiUserV5 {
        StoredApiUserV5 { output_clusters: fixture_clusters(), ..StoredApiUserV5::from_v4(&v4()) }
    }

    fn v6() -> StoredApiUserV6 {
        StoredApiUserV6 { network_access: Some(fixture_network_access()), ..StoredApiUserV6::from_v5(&v5()) }
    }

    fn v7() -> StoredApiUserV7 {
        StoredApiUserV7 {
            plan: Some(FIXTURE_PLAN.to_string()),
            filter: Some(FIXTURE_FILTER.to_string()),
            ..StoredApiUserV7::from_v6(&v6())
        }
    }

    fn v8() -> StoredApiUserV8 {
        StoredApiUserV8 {
            subsonic_password: Some("not-a-real-music-password".to_string()),
            player_features: Some(shared::model::PlayerFeaturesDto {
                source_switch: Some(true),
                joinable_streams: Some(true),
                recording: Some(shared::model::PlayerRecordingLevel::Private),
                recording_quota: Some(shared::model::ByteSize::new("10GB")),
                max_concurrent_recordings: Some(1),
                free_shared_joins: Some(true),
                max_free_shared_joins: Some(1),
                ..Default::default()
            }),
            ..StoredApiUserV8::from_v7(v7())
        }
    }

    /// Shared with the future-chain rehearsal, which needs a fully populated
    /// current record without a `Default` impl existing for one.
    pub(super) fn current_credentials() -> crate::user_repository::StoredProxyUserCredentials {
        crate::user_repository::StoredProxyUserCredentials::from(&super::ApiUserRecovery::from(&v8()))
    }

    /// Writes the database the way the code at `container_version` would have.
    ///
    /// Container 1 is produced by writing a v2 file and patching the version
    /// field, which is how the rest of this crate fabricates v1 fixtures: there
    /// is no v1 writer.
    fn write_container<V>(path: &Path, container_version: u16, value: V) -> io::Result<()>
    where
        V: Serialize + for<'de> serde::Deserialize<'de> + Clone,
    {
        if container_version == 3 {
            let mut tree = crate::BPlusTree::<String, V>::new();
            tree.insert(FIXTURE_KEY.to_string(), value);
            let _ = tree.store(path)?;
            return Ok(());
        }
        let mut tree = crate::bplustree::v2::BPlusTree::<String, V>::new();
        tree.insert(FIXTURE_KEY.to_string(), value);
        let _ = tree.store(path)?;
        if container_version == 1 {
            let mut file = OpenOptions::new().write(true).open(path)?;
            file.seek(SeekFrom::Start(4))?;
            file.write_all(&u32::from(container_version).to_le_bytes())?;
            file.sync_all()?;
        }
        Ok(())
    }

    fn write_value_version(path: &Path, container_version: u16, value_version: u8) -> io::Result<()> {
        match value_version {
            1 => write_container(path, container_version, v1()),
            2 => write_container(path, container_version, v2()),
            3 => write_container(path, container_version, v3()),
            4 => write_container(path, container_version, v4()),
            5 => write_container(path, container_version, v5()),
            6 => write_container(path, container_version, v6()),
            7 => write_container(path, container_version, v7()),
            8 => write_container(path, container_version, v8()),
            other => panic!("unsupported value version {other}"),
        }
    }

    struct Case {
        _dir: tempfile::TempDir,
        db_path: PathBuf,
        guard_path: PathBuf,
    }

    fn case(container_version: u16, value_version: u8) -> io::Result<Case> {
        let dir = tempdir()?;
        let db_path = dir.path().join(storage_const::API_USER_DB_FILE);
        let guard_path = startup_migration::user_db_merge_guard_path(dir.path());
        write_value_version(&db_path, container_version, value_version)?;
        Ok(Case { _dir: dir, db_path, guard_path })
    }

    /// Every one of the 24 combinations must end up readable as the current
    /// layout, with the fields that version actually carried preserved.
    #[test]
    fn api_user_recovery_matrix_every_container_and_value_version_imports() -> io::Result<()> {
        let mut failures = Vec::new();
        for container_version in SUPPORTED_CONTAINER_VERSIONS {
            for value_version in SUPPORTED_VALUE_VERSIONS {
                let case = case(container_version, value_version)?;
                let label = format!("container v{container_version} / value V{value_version}");

                if let Err(error) = startup_migration::migrate_user_db_schema(&case.db_path, &case.guard_path) {
                    failures.push(format!("{label}: import failed: {error}"));
                    continue;
                }
                let Ok(tree) = crate::BPlusTree::<String, StoredApiUserV8>::load(&case.db_path) else {
                    failures.push(format!("{label}: not readable as the current layout after import"));
                    continue;
                };
                let Some(user) = tree.query(&FIXTURE_KEY.to_string()) else {
                    failures.push(format!("{label}: the user disappeared during import"));
                    continue;
                };
                if user.username != FIXTURE_KEY {
                    failures.push(format!("{label}: username became {}", user.username));
                }
                if user.password != "not-a-real-password" {
                    failures.push(format!("{label}: password was not preserved"));
                }
                if user.max_connections != Some(3) {
                    failures.push(format!("{label}: max_connections became {:?}", user.max_connections));
                }
                // Each of these pins the layout that introduced the field. If
                // detection picks the wrong value version, the field it does
                // not know about reads back as its default and this catches it.
                let expected_timeshift = if value_version >= 2 { Some("+2") } else { None };
                if user.epg_request_timeshift.as_deref() != expected_timeshift {
                    failures.push(format!(
                        "{label}: epg_request_timeshift became {:?}, expected {expected_timeshift:?}",
                        user.epg_request_timeshift
                    ));
                }
                let expected_priority = (value_version >= 3).then_some(FIXTURE_PRIORITY);
                if user.priority != expected_priority {
                    failures
                        .push(format!("{label}: priority became {:?}, expected {expected_priority:?}", user.priority));
                }
                let expected_soft = (value_version >= 4).then_some(FIXTURE_SOFT_CONNECTIONS);
                if user.soft_connections != expected_soft {
                    failures.push(format!(
                        "{label}: soft_connections became {:?}, expected {expected_soft:?}",
                        user.soft_connections
                    ));
                }
                let expected_soft_priority = (value_version >= 4).then_some(FIXTURE_SOFT_PRIORITY);
                if user.soft_priority != expected_soft_priority {
                    failures.push(format!(
                        "{label}: soft_priority became {:?}, expected {expected_soft_priority:?}",
                        user.soft_priority
                    ));
                }
                // Layouts before V5 had no cluster field, and the documented
                // default for them is every cluster.
                let expected_clusters = if value_version >= 5 { fixture_clusters() } else { ClusterFlags::all() };
                if user.output_clusters != expected_clusters {
                    failures.push(format!(
                        "{label}: output_clusters became {:?}, expected {expected_clusters:?}",
                        user.output_clusters
                    ));
                }
                let expected_network = (value_version >= 6).then(fixture_network_access);
                if user.network_access != expected_network {
                    failures.push(format!(
                        "{label}: network_access became {:?}, expected {expected_network:?}",
                        user.network_access
                    ));
                }
                let expected_plan = (value_version >= 7).then(|| FIXTURE_PLAN.to_string());
                if user.plan != expected_plan {
                    failures.push(format!("{label}: plan became {:?}, expected {expected_plan:?}", user.plan));
                }
                let expected_filter = (value_version >= 7).then(|| FIXTURE_FILTER.to_string());
                if user.filter != expected_filter {
                    failures.push(format!("{label}: filter became {:?}, expected {expected_filter:?}", user.filter));
                }
                let expected_music_password = (value_version >= 8).then(|| "not-a-real-music-password".to_string());
                if user.subsonic_password != expected_music_password {
                    failures.push(format!(
                        "{label}: subsonic_password became {:?}, expected {expected_music_password:?}",
                        user.subsonic_password
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "{} of 21 matrix cases failed:\n{}", failures.len(), failures.join("\n"));
        Ok(())
    }

    /// A file that is not a B+Tree at all must be refused, not silently
    /// replaced with an empty database.
    #[test]
    fn api_user_recovery_matrix_a_corrupt_database_is_refused() -> io::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join(storage_const::API_USER_DB_FILE);
        let guard_path = startup_migration::user_db_merge_guard_path(dir.path());
        std::fs::write(&db_path, b"this is not a b+tree")?;

        assert!(
            startup_migration::migrate_user_db_schema(&db_path, &guard_path).is_err(),
            "a corrupt user database must be refused"
        );
        assert!(!guard_path.exists(), "a refused import must not leave a merge guard behind");
        Ok(())
    }

    /// A container version from the future is refused rather than guessed at.
    #[test]
    fn api_user_recovery_matrix_a_future_container_version_is_refused() -> io::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join(storage_const::API_USER_DB_FILE);
        let guard_path = startup_migration::user_db_merge_guard_path(dir.path());
        write_value_version(&db_path, 3, 7)?;
        // Stamp a container version this build has never heard of.
        let mut file = OpenOptions::new().write(true).open(&db_path)?;
        file.seek(SeekFrom::Start(4))?;
        file.write_all(&99u32.to_le_bytes())?;
        file.sync_all()?;
        drop(file);

        assert!(
            startup_migration::migrate_user_db_schema(&db_path, &guard_path).is_err(),
            "a future container version must be refused"
        );
        assert!(!guard_path.exists(), "a refused import must not leave a merge guard behind");
        Ok(())
    }

    /// A refused import must leave the file exactly as it found it.
    #[test]
    fn api_user_recovery_matrix_a_refused_import_does_not_touch_the_file() -> io::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join(storage_const::API_USER_DB_FILE);
        let guard_path = startup_migration::user_db_merge_guard_path(dir.path());
        write_value_version(&db_path, 3, 7)?;
        let mut file = OpenOptions::new().write(true).open(&db_path)?;
        file.seek(SeekFrom::Start(4))?;
        file.write_all(&99u32.to_le_bytes())?;
        file.sync_all()?;
        drop(file);
        let before = std::fs::read(&db_path)?;

        let _ = startup_migration::migrate_user_db_schema(&db_path, &guard_path);

        assert_eq!(std::fs::read(&db_path)?, before, "a refused import rewrote the database");
        Ok(())
    }

    /// A missing database is not an error: it is a first run.
    #[test]
    fn api_user_recovery_matrix_a_missing_database_is_not_a_failure() -> io::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join(storage_const::API_USER_DB_FILE);
        let guard_path = startup_migration::user_db_merge_guard_path(dir.path());

        assert!(!startup_migration::migrate_user_db_schema(&db_path, &guard_path)?);
        assert!(!guard_path.exists());
        Ok(())
    }

    /// The fixtures must not carry anything that looks like a real secret.
    #[test]
    fn api_user_recovery_matrix_fixtures_use_obviously_fake_credentials() {
        let user = v1();
        assert!(user.password.starts_with("not-a-real-"), "fixture password must be obviously fake");
        assert!(
            user.token.as_deref().is_some_and(|token| token.starts_with("not-a-real-")),
            "fixture token must be obviously fake"
        );
    }

    /// Guards the import order the matrix depends on: `ClusterFlags::all()` is
    /// the documented default for layouts that predate output clusters.
    #[test]
    fn api_user_recovery_matrix_layouts_without_clusters_default_to_all() {
        assert_eq!(StoredApiUserV8::from_v2(&v2()).output_clusters, ClusterFlags::all());
    }

    /// Legacy data reaches normalized recovery before anything can mutate it.
    ///
    /// Not because the importer exports on its way past, but structurally:
    /// every mutation path opens the repository first, and opening a database
    /// that has no history adopts it. So the normalized generation exists
    /// before the first write, whatever that write turns out to be.
    #[test]
    fn api_user_recovery_matrix_legacy_data_is_normalized_before_any_mutation() -> io::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join(storage_const::API_USER_DB_FILE);
        let guard_path = startup_migration::user_db_merge_guard_path(dir.path());
        // A legacy container holding a layout four versions behind current.
        write_value_version(&db_path, 2, 3)?;
        assert!(startup_migration::migrate_user_db_schema(&db_path, &guard_path)?);

        let (mut repository, report) = super::ApiUserRepository::open(&db_path, dir.path())?;
        assert_eq!(
            report.action,
            tuliprox_btree::RecoveryOpenAction::Adopted,
            "the first open of a migrated database must take it under management"
        );
        assert!(dir.path().join("api_user_recovery").is_dir(), "the generation must be on disk after open");

        let users = repository.load()?;
        assert_eq!(users.len(), 1, "the migrated user must be present in recovery");
        let (key, user) = &users[0];
        assert_eq!(key, FIXTURE_KEY);
        assert_eq!(user.username, FIXTURE_KEY);
        assert_eq!(user.password, "not-a-real-password");
        assert_eq!(user.priority, Some(FIXTURE_PRIORITY));
        assert_eq!(user.epg_request_timeshift.as_deref(), Some("+2"));
        Ok(())
    }

    /// The normalized record survives a restart, which is what makes it a
    /// migration target rather than a cache.
    #[test]
    fn api_user_recovery_matrix_the_normalized_generation_survives_reopen() -> io::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join(storage_const::API_USER_DB_FILE);
        let guard_path = startup_migration::user_db_merge_guard_path(dir.path());
        write_value_version(&db_path, 2, 3)?;
        assert!(startup_migration::migrate_user_db_schema(&db_path, &guard_path)?);

        let (_, first) = super::ApiUserRepository::open(&db_path, dir.path())?;
        assert_eq!(first.action, tuliprox_btree::RecoveryOpenAction::Adopted);

        let (mut repository, second) = super::ApiUserRepository::open(&db_path, dir.path())?;
        assert_eq!(
            second.action,
            tuliprox_btree::RecoveryOpenAction::Opened,
            "adoption happens once; later opens must find a tracked database"
        );
        assert_eq!(repository.load()?.len(), 1);
        Ok(())
    }

    #[test]
    fn api_user_recovery_matrix_music_password_survives_migration_and_journal_reopen() -> io::Result<()> {
        let dir = tempdir()?;
        let db_path = dir.path().join(storage_const::API_USER_DB_FILE);
        let guard_path = startup_migration::user_db_merge_guard_path(dir.path());
        write_value_version(&db_path, 3, 8)?;
        let _ = startup_migration::migrate_user_db_schema(&db_path, &guard_path)?;

        let (mut repository, _) = super::ApiUserRepository::open(&db_path, dir.path())?;
        let users = repository.load()?;
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].1.subsonic_password.as_deref(), Some("not-a-real-music-password"));

        let (mut reopened, _) = super::ApiUserRepository::open(&db_path, dir.path())?;
        let users = reopened.load()?;
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].1.subsonic_password.as_deref(), Some("not-a-real-music-password"));

        let _ = super::ApiUserRepository::rebuild_from_history(&db_path, dir.path())?;
        let (mut rebuilt, _) = super::ApiUserRepository::open(&db_path, dir.path())?;
        let users = rebuilt.load()?;
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].1.subsonic_password.as_deref(), Some("not-a-real-music-password"));
        Ok(())
    }

    /// Nothing an operator or a log can see may carry a credential.
    ///
    /// Counts, revisions and schema versions are fine; the secret itself is
    /// not. The fixture password is a marker string so a leak anywhere in a
    /// rendered report or error is unambiguous.
    #[test]
    fn api_user_recovery_matrix_reports_and_errors_carry_no_secrets() -> io::Result<()> {
        const MARKER_PASSWORD: &str = "LEAK-MARKER-PASSWORD";
        const MARKER_TOKEN: &str = "LEAK-MARKER-TOKEN";

        let dir = tempdir()?;
        let db_path = dir.path().join(storage_const::API_USER_DB_FILE);
        let mut value = v7();
        value.password = MARKER_PASSWORD.to_string();
        value.token = Some(MARKER_TOKEN.to_string());
        write_container(&db_path, 3, value)?;

        let (mut repository, report) = super::ApiUserRepository::open(&db_path, dir.path())?;
        let rendered_report = format!("{report:?}");

        // The record itself must still round-trip, or this test would pass by
        // simply having lost the data.
        let users = repository.load()?;
        assert_eq!(users[0].1.password, MARKER_PASSWORD, "the credential must survive the round trip");

        assert!(!rendered_report.contains(MARKER_PASSWORD), "a password reached a report: {rendered_report}");
        assert!(!rendered_report.contains(MARKER_TOKEN), "a token reached a report: {rendered_report}");

        // A refused open is the other surface an operator sees.
        let corrupt_dir = tempdir()?;
        let corrupt_db = corrupt_dir.path().join(storage_const::API_USER_DB_FILE);
        std::fs::write(&corrupt_db, format!("not a b+tree {MARKER_PASSWORD}"))?;
        if let Err(error) = super::ApiUserRepository::open(&corrupt_db, corrupt_dir.path()) {
            let rendered = format!("{error}");
            assert!(!rendered.contains(MARKER_PASSWORD), "a password reached an error: {rendered}");
        }
        Ok(())
    }
}

/// A rehearsal for the change this module exists to survive.
///
/// The normalized record is field-named so that a future change to the
/// credential shape is a migration rather than a reinterpretation of bytes.
/// Nothing proves that until a second version exists, so these simulate one:
/// schemas at version 2 and 3 that rename and add fields, run against
/// generations written at version 1 and 2.
///
/// This axis is unrelated to the legacy positional V1-V7 numbering.
#[cfg(test)]
mod future_chain {
    use super::{ApiUserRecoverySchema, ApiUserRepository};
    use crate::user_repository::StoredProxyUserCredentials;
    use serde_json::Value;
    use std::{io, path::Path};
    use tempfile::tempdir;
    use tuliprox_btree::{
        BPlusTreeRecoveryJournal, RecoveryBatch, RecoveryOperation, RecoveryPaths, RecoveryPolicy, RecoverySchema,
    };

    const USERNAME: &str = "fixture-user";
    const PASSWORD: &str = "not-a-real-password";

    fn invalid(message: impl Into<String>) -> io::Error { io::Error::new(io::ErrorKind::InvalidData, message.into()) }

    /// What the record is expected to look like once it reaches version 3.
    #[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
    struct FutureApiUser {
        username: String,
        password: String,
        /// Renamed from `plan` by the 2 -> 3 step.
        plan_id: Option<String>,
        /// Introduced by the 1 -> 2 step.
        locale: Option<String>,
    }

    /// What a build at version 2 would have had: `plan` not yet renamed.
    ///
    /// Using the version 3 type here instead would decode a version 2 record
    /// into a field that does not exist yet, silently dropping `plan` - which
    /// is exactly the failure this rehearsal is meant to catch.
    #[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
    struct FutureApiUserV2 {
        username: String,
        password: String,
        plan: Option<String>,
        locale: Option<String>,
    }

    /// The 1 -> 2 step: a new field appears with a default.
    fn step_one_to_two(mut value: Value) -> io::Result<Value> {
        let object = value.as_object_mut().ok_or_else(|| invalid("recovery record is not an object"))?;
        object.entry("locale").or_insert(Value::Null);
        Ok(value)
    }

    /// The 2 -> 3 step: a field is renamed, which is exactly what positional
    /// encoding could never survive.
    fn step_two_to_three(mut value: Value) -> io::Result<Value> {
        let object = value.as_object_mut().ok_or_else(|| invalid("recovery record is not an object"))?;
        let plan = object.remove("plan").unwrap_or(Value::Null);
        object.insert("plan_id".to_string(), plan);
        Ok(value)
    }

    /// Shares `NAME` with the real schema so it reads the same generations.
    struct SchemaV2;

    impl RecoverySchema<String, FutureApiUserV2> for SchemaV2 {
        const NAME: &'static str = "api_user";
        const CURRENT_VERSION: u32 = 2;

        fn encode_key(&self, key: &String) -> io::Result<Value> { Ok(Value::String(key.clone())) }

        fn migrate_key_one(&self, _from: u32, key: Value) -> io::Result<Value> { Ok(key) }

        fn decode_current_key(&self, key: Value) -> io::Result<String> {
            key.as_str().map(str::to_owned).ok_or_else(|| invalid("key is not a string"))
        }

        fn encode_current(&self, value: &FutureApiUserV2) -> io::Result<Value> {
            serde_json::to_value(value).map_err(|error| invalid(error.to_string()))
        }

        fn migrate_one(&self, from: u32, value: Value) -> io::Result<Value> {
            match from {
                1 => step_one_to_two(value),
                other => Err(invalid(format!("no api user migration from version {other}"))),
            }
        }

        fn decode_current(&self, value: Value) -> io::Result<FutureApiUserV2> {
            serde_json::from_value(value).map_err(|error| invalid(error.to_string()))
        }
    }

    struct SchemaV3;

    impl RecoverySchema<String, FutureApiUser> for SchemaV3 {
        const NAME: &'static str = "api_user";
        const CURRENT_VERSION: u32 = 3;

        fn encode_key(&self, key: &String) -> io::Result<Value> { Ok(Value::String(key.clone())) }

        fn migrate_key_one(&self, _from: u32, key: Value) -> io::Result<Value> { Ok(key) }

        fn decode_current_key(&self, key: Value) -> io::Result<String> {
            key.as_str().map(str::to_owned).ok_or_else(|| invalid("key is not a string"))
        }

        fn encode_current(&self, value: &FutureApiUser) -> io::Result<Value> {
            serde_json::to_value(value).map_err(|error| invalid(error.to_string()))
        }

        fn migrate_one(&self, from: u32, value: Value) -> io::Result<Value> {
            match from {
                1 => step_one_to_two(value),
                2 => step_two_to_three(value),
                other => Err(invalid(format!("no api user migration from version {other}"))),
            }
        }

        fn decode_current(&self, value: Value) -> io::Result<FutureApiUser> {
            serde_json::from_value(value).map_err(|error| invalid(error.to_string()))
        }
    }

    type JournalV2 = BPlusTreeRecoveryJournal<String, FutureApiUserV2, SchemaV2>;
    type JournalV3 = BPlusTreeRecoveryJournal<String, FutureApiUser, SchemaV3>;

    fn paths(root: &Path) -> RecoveryPaths {
        RecoveryPaths { database: root.join("api_user.db"), directory: root.join("api_user_recovery") }
    }

    fn a_user() -> StoredProxyUserCredentials {
        let mut user = super::matrix::current_credentials();
        user.username = USERNAME.to_string();
        user.password = PASSWORD.to_string();
        user.plan = Some("fixture-plan".to_string());
        user
    }

    /// Writes a version 1 generation using the real schema.
    fn seed_version_one(root: &Path) -> io::Result<()> {
        let (mut repository, _) = ApiUserRepository::open(&paths(root).database, root)?;
        repository.commit(vec![(USERNAME.to_string(), a_user())])
    }

    /// The whole chain: a generation written at 1, read by a build at 3.
    #[test]
    fn recovery_v1_migrates_through_v2_to_v3() -> io::Result<()> {
        let dir = tempdir()?;
        seed_version_one(dir.path())?;

        let (mut journal, _) = JournalV3::open(paths(dir.path()), SchemaV3, RecoveryPolicy::default())?;
        let entries = journal.entries()?;

        assert_eq!(entries.len(), 1);
        let (key, user) = &entries[0];
        assert_eq!(key, USERNAME);
        assert_eq!(
            user,
            &FutureApiUser {
                username: USERNAME.to_string(),
                password: PASSWORD.to_string(),
                // Carried across the rename rather than lost.
                plan_id: Some("fixture-plan".to_string()),
                locale: None,
            }
        );
        Ok(())
    }

    /// The shorter hop, which must not depend on having gone through 1.
    #[test]
    fn recovery_v2_migrates_to_v3() -> io::Result<()> {
        let dir = tempdir()?;
        seed_version_one(dir.path())?;

        // A build at version 2 reads the version 1 generation and writes it
        // forward, leaving a genuine version 2 generation behind.
        {
            let (mut journal, _) = JournalV2::open(paths(dir.path()), SchemaV2, RecoveryPolicy::default())?;
            let entries = journal.entries()?;
            assert_eq!(entries[0].1.plan, Some("fixture-plan".to_string()), "version 2 still calls it `plan`");
            let operations =
                entries.into_iter().map(|(key, value)| RecoveryOperation::Upsert(key, value)).collect::<Vec<_>>();
            let _ = journal.apply_batch(RecoveryBatch::new(operations))?;
        }

        let (mut journal, _) = JournalV3::open(paths(dir.path()), SchemaV3, RecoveryPolicy::default())?;
        let entries = journal.entries()?;

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].1.plan_id, Some("fixture-plan".to_string()));
        assert_eq!(entries[0].1.password, PASSWORD);
        Ok(())
    }

    /// A generation from a version this build has never heard of is refused,
    /// not guessed at.
    #[test]
    fn a_generation_from_the_future_is_refused() -> io::Result<()> {
        let dir = tempdir()?;
        seed_version_one(dir.path())?;
        {
            let (mut journal, _) = JournalV3::open(paths(dir.path()), SchemaV3, RecoveryPolicy::default())?;
            let entries = journal.entries()?;
            let operations =
                entries.into_iter().map(|(key, value)| RecoveryOperation::Upsert(key, value)).collect::<Vec<_>>();
            let _ = journal.apply_batch(RecoveryBatch::new(operations))?;
        }

        // The original schema is at version 1 and must refuse a version 3
        // generation rather than reinterpret it.
        let result = BPlusTreeRecoveryJournal::<String, StoredProxyUserCredentials, ApiUserRecoverySchema>::open(
            paths(dir.path()),
            ApiUserRecoverySchema,
            RecoveryPolicy::default(),
        );
        assert!(result.is_err(), "a generation from a future schema must be refused");
        Ok(())
    }
}

/// What a half-finished adoption leaves behind.
///
/// Adopting the User API database is a staged operation, and every stage can
/// fail. The requirement is the same at each one: whatever was already stored
/// must still be there afterwards. A failure that loses the previous contents
/// is worse than no adoption at all.
#[cfg(test)]
mod staged_adoption {
    use super::ApiUserRepository;
    use crate::user_repository::StoredProxyUserCredentials;
    use std::{io, path::Path};
    use tempfile::tempdir;
    use tuliprox_btree::RecoveryFaultPoint;

    fn db_path(root: &Path) -> std::path::PathBuf { root.join("api_user.db") }

    fn user(username: &str) -> (String, StoredProxyUserCredentials) {
        let mut stored = super::matrix::current_credentials();
        stored.username = username.to_string();
        (username.to_string(), stored)
    }

    fn seeded(root: &Path) -> io::Result<()> {
        let (mut repository, _) = ApiUserRepository::open(&db_path(root), root)?;
        repository.commit(vec![user("first")])
    }

    /// Every fault point must leave a coherent stored set behind.
    ///
    /// Not "the write never happened": once a journal record reaches the file
    /// it may legitimately replay on reopen, so some of these fault points
    /// leave the new user in place. The invariant that matters is that the
    /// result is always exactly one of the two states, never empty and never
    /// a mixture.
    #[test]
    fn a_failed_commit_always_leaves_a_coherent_set() -> io::Result<()> {
        let faults = [
            RecoveryFaultPoint::BeforeJournalAppend,
            RecoveryFaultPoint::DuringJournalAppend,
            RecoveryFaultPoint::BeforeJournalSync,
            RecoveryFaultPoint::DuringDatabaseBatch,
            RecoveryFaultPoint::DuringDatabaseCommit,
        ];

        for fault in faults {
            let dir = tempdir()?;
            seeded(dir.path())?;

            {
                let (mut repository, _) = ApiUserRepository::open(&db_path(dir.path()), dir.path())?;
                repository.inject_fault(Some(fault));
                assert!(
                    repository.commit(vec![user("second")]).is_err(),
                    "{fault:?}: the commit must fail with a fault injected"
                );
            }

            // Reopening is the operator's next move after a crash.
            let (mut repository, _) = ApiUserRepository::open(&db_path(dir.path()), dir.path())?;
            let users = repository.load()?;
            assert_eq!(users.len(), 1, "{fault:?}: the stored set must hold exactly one user, got {users:?}");
            assert!(
                users[0].0 == "first" || users[0].0 == "second",
                "{fault:?}: the stored user is neither of the two coherent states: {}",
                users[0].0
            );
        }
        Ok(())
    }

    /// The two points before anything durable is written must not apply.
    #[test]
    fn a_fault_before_the_journal_is_written_does_not_apply() -> io::Result<()> {
        for fault in [RecoveryFaultPoint::BeforeJournalAppend, RecoveryFaultPoint::DuringJournalAppend] {
            let dir = tempdir()?;
            seeded(dir.path())?;

            {
                let (mut repository, _) = ApiUserRepository::open(&db_path(dir.path()), dir.path())?;
                repository.inject_fault(Some(fault));
                assert!(repository.commit(vec![user("second")]).is_err());
            }

            let (mut repository, _) = ApiUserRepository::open(&db_path(dir.path()), dir.path())?;
            let users = repository.load()?;
            assert_eq!(users[0].0, "first", "{fault:?}: a write that never reached the journal was applied");
        }
        Ok(())
    }

    /// A fault after the journal record is durable is a committed write, so
    /// reopening must show it rather than lose it.
    #[test]
    fn a_fault_after_the_journal_is_durable_still_commits() -> io::Result<()> {
        let dir = tempdir()?;
        seeded(dir.path())?;

        {
            let (mut repository, _) = ApiUserRepository::open(&db_path(dir.path()), dir.path())?;
            repository.inject_fault(Some(RecoveryFaultPoint::AfterJournalSync));
            let _ = repository.commit(vec![user("second")]);
        }

        let (mut repository, _) = ApiUserRepository::open(&db_path(dir.path()), dir.path())?;
        let users = repository.load()?;
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].0, "second", "a durable journal record must survive the reopen");
        Ok(())
    }

    /// A repository that failed mid-write refuses further writes until it is
    /// reopened, rather than continuing from an uncertain state.
    #[test]
    fn a_failed_repository_refuses_further_writes_until_reopened() -> io::Result<()> {
        let dir = tempdir()?;
        seeded(dir.path())?;

        let (mut repository, _) = ApiUserRepository::open(&db_path(dir.path()), dir.path())?;
        repository.inject_fault(Some(RecoveryFaultPoint::DuringJournalAppend));
        assert!(repository.commit(vec![user("second")]).is_err());

        repository.inject_fault(None);
        assert!(
            repository.commit(vec![user("third")]).is_err(),
            "a repository that failed mid-write must not accept another write"
        );
        Ok(())
    }
}
