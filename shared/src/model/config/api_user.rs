use crate::{
    defaults::{
        default_as_true, default_user_priority, is_cluster_optional, is_default_user_priority, is_false, is_true,
    },
    error::TuliproxError,
    model::{ClusterFlags, NetworkAccessDto, ProxyType, ProxyUserStatus, XtreamCluster},
    utils::{deserialize_timestamp, is_blank_optional_string},
};

/// Prefix of the music state keys of accounts that carry a music
/// id. A username may start with it: it then only collides when
/// another account carries the id behind the prefix, and duplicate
/// startup accounts lose their music state access instead.
pub const MUSIC_STATE_KEY_PREFIX: &str = "music:";

#[derive(Debug, Copy, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub enum UserConnectionPermission {
    Exhausted,
    Allowed,
    GracePeriod,
}

/// One proxy-by-network rule of a user: when the client address is in
/// `networks`, this rule's `proxy` mode counts instead of the user mode.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProxyByNetworkDto {
    #[serde(default)]
    pub networks: Vec<String>,
    #[serde(default)]
    pub proxy: ProxyType,
}

impl ProxyByNetworkDto {
    /// Trims and canonicalizes the networks of this rule.
    pub fn prepare(&mut self, username: &str) -> Result<(), TuliproxError> {
        self.networks = normalized_networks(&self.networks, username)?;
        Ok(())
    }

    pub fn validate(&self, username: &str) -> Result<(), TuliproxError> {
        normalized_networks(&self.networks, username)?;
        Ok(())
    }
}

/// The canonical form of `networks`, or an error naming the user and the value.
fn normalized_networks(networks: &[String], username: &str) -> Result<Vec<String>, TuliproxError> {
    let mut deduped = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for network in networks {
        let trimmed = network.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(canonical) = crate::model::canonical_cidr(trimmed) else {
            return Err(TuliproxError::ProxyUser(format!(
                "Invalid proxy_by_network for user {username}: invalid network '{trimmed}'"
            )));
        };
        if seen.insert(canonical.clone()) {
            deduped.push(canonical);
        }
    }
    if deduped.is_empty() {
        return Err(TuliproxError::ProxyUser(format!(
            "Invalid proxy_by_network for user {username}: empty networks list []"
        )));
    }
    Ok(deduped)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProxyUserCredentialsDto {
    pub username: String,
    pub password: String,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub token: Option<String>,
    #[serde(default = "ProxyType::default")]
    pub proxy: ProxyType,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub server: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub epg_timeshift: Option<String>,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub epg_request_timeshift: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_timestamp", skip_serializing_if = "Option::is_none")]
    pub exp_date: Option<i64>,
    #[serde(default)]
    pub max_connections: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ProxyUserStatus>,
    #[serde(default, skip_serializing_if = "is_cluster_optional")]
    pub output_clusters: Option<ClusterFlags>,
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub ui_enabled: bool,
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub comment: Option<String>,
    #[serde(default = "default_user_priority", skip_serializing_if = "is_default_user_priority")]
    pub priority: i8,
    #[serde(default)]
    pub soft_connections: u16,
    #[serde(default = "default_user_priority", skip_serializing_if = "is_default_user_priority")]
    pub soft_priority: i8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_access: Option<NetworkAccessDto>,
    /// Capability tier referencing a plan name from the api-proxy `plans` list.
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub plan: Option<String>,
    /// Filter DSL restricting visible content; AND-combined with the plan filter.
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player_features: Option<crate::model::PlayerFeaturesDto>,
    /// Optional music-only password. When set, the music API accepts
    /// only it; it never grants IPTV access.
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub subsonic_password: Option<String>,
    /// Stable per-account id that keys the music user state. Accounts
    /// get a generated id at startup or on save; without one they have
    /// no music state access.
    #[serde(default, skip_serializing_if = "is_blank_optional_string")]
    pub music_id: Option<String>,
    /// Show the earliest expiry of the target's inputs as the account expiry.
    #[serde(default, skip_serializing_if = "is_false")]
    pub exp_date_from_inputs: bool,
    /// Proxy mode by client network; the first matching rule wins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_by_network: Option<Vec<ProxyByNetworkDto>>,
}

impl ProxyUserCredentialsDto {
    pub fn prepare(&mut self) -> Result<(), TuliproxError> { self.prepare_with_templates(None) }

    pub fn prepare_with_templates(
        &mut self,
        templates: Option<&[crate::model::PatternTemplate]>,
    ) -> Result<(), TuliproxError> {
        self.trim();
        if let Some(na) = &mut self.network_access {
            na.prepare()?;
            if na.is_empty() {
                self.network_access = None;
            }
        }
        if let Some(rules) = &mut self.proxy_by_network {
            for rule in rules.iter_mut() {
                rule.prepare(&self.username)?;
            }
            if rules.is_empty() {
                self.proxy_by_network = None;
            }
        }
        if let Some(filter) = &self.filter {
            crate::foundation::get_filter(filter, templates)
                .map_err(|err| TuliproxError::ProxyUser(format!("Invalid filter for user {}: {err}", self.username)))?;
        }
        if let Some(features) = &mut self.player_features {
            features.prepare()?;
            if features.is_empty() {
                self.player_features = None;
            }
        }
        Ok(())
    }

    fn trim(&mut self) {
        self.username = self.username.trim().to_string();
        self.password = self.password.trim().to_string();
        match &self.token {
            None => {}
            Some(tkn) => {
                self.token = Some(tkn.trim().to_string());
            }
        }
        if let Some(plan) = &self.plan {
            let trimmed = plan.trim();
            self.plan = if trimmed.is_empty() { None } else { Some(trimmed.to_string()) };
        }
        if let Some(filter) = &self.filter {
            let trimmed = filter.trim();
            self.filter = if trimmed.is_empty() { None } else { Some(trimmed.to_string()) };
        }
        if let Some(password) = &self.subsonic_password {
            let trimmed = password.trim();
            self.subsonic_password = if trimmed.is_empty() { None } else { Some(trimmed.to_string()) };
        }
        if let Some(music_id) = &self.music_id {
            let trimmed = music_id.trim();
            self.music_id = if trimmed.is_empty() { None } else { Some(trimmed.to_string()) };
        }
    }

    pub fn validate(&self) -> Result<(), TuliproxError> {
        if self.username.is_empty() {
            return Err(TuliproxError::ProxyUser("Username required".to_string()));
        }
        if self.password.is_empty() {
            return Err(TuliproxError::ProxyUser("Password required".to_string()));
        }
        if let Some(features) = &self.player_features {
            features.validate()?;
        }
        if let Some(rules) = &self.proxy_by_network {
            for rule in rules {
                rule.validate(&self.username)?;
            }
        }
        Ok(())
    }

    pub fn is_active(&self) -> bool {
        if let Some(status) = &self.status {
            if matches!(
                status,
                ProxyUserStatus::Expired
                    | ProxyUserStatus::Banned
                    | ProxyUserStatus::Disabled
                    | ProxyUserStatus::Pending
            ) {
                return false;
            }
        }
        if let Some(exp_date) = self.exp_date {
            let now = chrono::Utc::now().timestamp();
            if exp_date < now {
                return false;
            }
        }
        true
    }

    pub fn allows_cluster(&self, cluster: XtreamCluster) -> bool {
        self.output_clusters.as_ref().is_none_or(|output_clusters| match cluster {
            XtreamCluster::Live => output_clusters.contains(ClusterFlags::Live),
            XtreamCluster::Video => output_clusters.contains(ClusterFlags::Vod),
            XtreamCluster::Series => output_clusters.contains(ClusterFlags::Series),
        })
    }
}

impl Default for ProxyUserCredentialsDto {
    fn default() -> Self {
        Self {
            username: String::new(),
            password: String::new(),
            token: None,
            proxy: ProxyType::default(),
            server: None,
            epg_timeshift: None,
            epg_request_timeshift: None,
            created_at: None,
            exp_date: None,
            max_connections: 0,
            status: None,
            output_clusters: None,
            ui_enabled: default_as_true(),
            comment: None,
            priority: default_user_priority(),
            soft_connections: 0,
            soft_priority: default_user_priority(),
            network_access: None,
            plan: None,
            filter: None,
            player_features: None,
            subsonic_password: None,
            music_id: None,
            exp_date_from_inputs: false,
            proxy_by_network: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_with_templates_preserves_filter_references() {
        let mut template = crate::model::PatternTemplate {
            name: "groups".to_owned(),
            value: crate::model::TemplateValue::Single("Sports".to_owned()),
            placeholder: String::new(),
        };
        template.prepare();
        let raw = r#"Group = "!groups!""#;
        let mut user = ProxyUserCredentialsDto { filter: Some(raw.to_owned()), ..Default::default() };
        assert!(user.prepare_with_templates(Some(&[template])).is_ok());
        assert_eq!(user.filter.as_deref(), Some(raw));
        assert!(user.prepare().is_err());
        assert!(serde_json::to_string(&user).is_ok_and(|json| json.contains("!groups!")));
    }

    #[test]
    fn proxy_user_credentials_output_clusters_none_preserved() {
        let value = serde_json::json!({
            "username": "alice",
            "password": "secret"
        });

        let user: ProxyUserCredentialsDto = serde_json::from_value(value).expect("user should deserialize");

        assert_eq!(user.output_clusters, None);
    }

    #[test]
    fn proxy_user_credentials_roundtrip_preserves_output_clusters() {
        let user = ProxyUserCredentialsDto {
            username: "alice".to_string(),
            password: "secret".to_string(),
            output_clusters: Some(ClusterFlags::Live | ClusterFlags::Series),
            ..ProxyUserCredentialsDto::default()
        };

        let serialized = serde_json::to_value(&user).expect("user should serialize");
        let deserialized: ProxyUserCredentialsDto =
            serde_json::from_value(serialized).expect("user should deserialize");

        assert_eq!(deserialized.output_clusters, Some(ClusterFlags::Live | ClusterFlags::Series));
    }

    #[test]
    fn proxy_user_credentials_roundtrip_preserves_empty_output_clusters() {
        let user = ProxyUserCredentialsDto {
            username: "alice".to_string(),
            password: "secret".to_string(),
            output_clusters: Some(ClusterFlags::empty()),
            ..ProxyUserCredentialsDto::default()
        };

        let serialized = serde_json::to_value(&user).expect("user should serialize");
        let deserialized: ProxyUserCredentialsDto =
            serde_json::from_value(serialized).expect("user should deserialize");

        assert_eq!(deserialized.output_clusters, Some(ClusterFlags::empty()));
    }

    #[test]
    fn prepare_rejects_invalid_country_in_network_access() {
        let mut user = ProxyUserCredentialsDto {
            username: "alice".to_string(),
            password: "secret".to_string(),
            network_access: Some(NetworkAccessDto {
                allowed_countries: Some(vec!["INVALID".to_string()]),
                allowed_networks: None,
            }),
            ..Default::default()
        };
        assert!(user.prepare().is_err());
    }

    #[test]
    fn prepare_rejects_invalid_cidr_in_network_access() {
        let mut user = ProxyUserCredentialsDto {
            username: "alice".to_string(),
            password: "secret".to_string(),
            network_access: Some(NetworkAccessDto {
                allowed_countries: None,
                allowed_networks: Some(vec!["not-a-cidr".to_string()]),
            }),
            ..Default::default()
        };
        assert!(user.prepare().is_err());
    }

    #[test]
    fn prepare_rejects_cidr_with_extra_segment() {
        let mut user = ProxyUserCredentialsDto {
            username: "alice".to_string(),
            password: "secret".to_string(),
            network_access: Some(NetworkAccessDto {
                allowed_countries: None,
                allowed_networks: Some(vec!["10.0.0.0/8/extra".to_string()]),
            }),
            ..Default::default()
        };
        assert!(user.prepare().is_err());
    }

    #[test]
    fn prepare_normalizes_empty_network_access_to_none() {
        let mut user = ProxyUserCredentialsDto {
            username: "alice".to_string(),
            password: "secret".to_string(),
            network_access: Some(NetworkAccessDto { allowed_countries: Some(vec![]), allowed_networks: Some(vec![]) }),
            ..Default::default()
        };
        user.prepare().unwrap();
        assert_eq!(user.network_access, None);
    }

    #[test]
    fn prepare_normalizes_and_deduplicates_network_access() {
        let mut user = ProxyUserCredentialsDto {
            username: "alice".to_string(),
            password: "secret".to_string(),
            network_access: Some(NetworkAccessDto {
                allowed_countries: Some(vec!["de".to_string(), "DE".to_string(), "at".to_string()]),
                allowed_networks: Some(vec![
                    "10.0.0.1/8".to_string(), // non-canonical, normalized to 10.0.0.0/8
                    "10.0.0.0/8".to_string(), // duplicate after normalization
                    "192.168.1.0/24".to_string(),
                ]),
            }),
            ..Default::default()
        };
        user.prepare().unwrap();
        let na = user.network_access.as_ref();
        assert!(na.is_some());
        if let Some(na) = na {
            assert_eq!(na.allowed_countries, Some(vec!["DE".to_string(), "AT".to_string()]));
            assert_eq!(na.allowed_networks.as_ref().map(std::vec::Vec::len), Some(2));
            assert!(na.allowed_networks.as_ref().is_some_and(|networks| networks.iter().any(|n| n == "10.0.0.0/8")));
            assert!(na
                .allowed_networks
                .as_ref()
                .is_some_and(|networks| networks.iter().any(|n| n == "192.168.1.0/24")));
        }
    }

    #[test]
    fn prepare_rejects_zero_numeric_player_features() {
        let mut user = ProxyUserCredentialsDto {
            username: "alice".to_string(),
            password: "secret".to_string(),
            player_features: Some(crate::model::PlayerFeaturesDto {
                recording_quota: Some(crate::model::ByteSize::new("0")),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(user.prepare().is_err());

        user.player_features =
            Some(crate::model::PlayerFeaturesDto { max_concurrent_recordings: Some(0), ..Default::default() });
        assert!(user.prepare().is_err());

        user.player_features =
            Some(crate::model::PlayerFeaturesDto { max_recording_rules: Some(0), ..Default::default() });
        assert!(user.prepare().is_err());

        user.player_features =
            Some(crate::model::PlayerFeaturesDto { max_free_shared_joins: Some(0), ..Default::default() });
        assert!(user.prepare().is_err());
    }

    #[test]
    fn subsonic_password_is_trimmed_and_blank_becomes_none() {
        let mut user = ProxyUserCredentialsDto {
            username: "alice".to_string(),
            password: "secret".to_string(),
            subsonic_password: Some("  pass-123  ".to_string()),
            ..Default::default()
        };
        user.prepare().expect("prepare");
        assert_eq!(user.subsonic_password.as_deref(), Some("pass-123"));

        user.subsonic_password = Some("   ".to_string());
        user.prepare().expect("prepare blank key");
        assert_eq!(user.subsonic_password, None);
    }

    #[test]
    fn subsonic_password_round_trips_and_is_omitted_when_unset() {
        let user = ProxyUserCredentialsDto {
            username: "alice".to_string(),
            password: "secret".to_string(),
            subsonic_password: Some("pass-123".to_string()),
            ..Default::default()
        };
        let json = serde_json::to_string(&user).expect("serialize");
        assert!(json.contains("\"subsonic_password\":\"pass-123\""));
        let parsed: ProxyUserCredentialsDto = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed.subsonic_password.as_deref(), Some("pass-123"));

        let bare = ProxyUserCredentialsDto {
            username: "bob".to_string(),
            password: "secret".to_string(),
            ..Default::default()
        };
        let bare_json = serde_json::to_string(&bare).expect("serialize bare");
        assert!(!bare_json.contains("subsonic_password"));
    }

    #[test]
    fn music_id_is_trimmed_blank_becomes_none_and_round_trips() {
        let mut user = ProxyUserCredentialsDto {
            username: "alice".to_string(),
            password: "secret".to_string(),
            music_id: Some("  abc123  ".to_string()),
            ..Default::default()
        };
        user.prepare().expect("prepare");
        assert_eq!(user.music_id.as_deref(), Some("abc123"));

        user.music_id = Some("   ".to_string());
        user.prepare().expect("prepare blank id");
        assert_eq!(user.music_id, None);

        user.music_id = Some("abc123".to_string());
        let json = serde_json::to_string(&user).expect("serialize");
        assert!(json.contains("\"music_id\":\"abc123\""));
        let parsed: ProxyUserCredentialsDto = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed.music_id.as_deref(), Some("abc123"));

        let bare = ProxyUserCredentialsDto {
            username: "bob".to_string(),
            password: "secret".to_string(),
            ..Default::default()
        };
        let bare_json = serde_json::to_string(&bare).expect("serialize bare");
        assert!(!bare_json.contains("music_id"));
        let bare: ProxyUserCredentialsDto =
            serde_json::from_str(r#"{"username":"carol","password":"secret"}"#).expect("row without music id");
        assert_eq!(bare.music_id, None);
    }

    #[test]
    fn prepare_and_validate_accept_username_with_music_prefix() {
        let mut user = ProxyUserCredentialsDto {
            username: "music:evil".to_string(),
            password: "secret".to_string(),
            ..Default::default()
        };
        assert!(user.prepare().is_ok(), "an existing music: username must keep loading");
        assert_eq!(user.username, "music:evil");
        assert!(user.validate().is_ok(), "an existing music: username must stay valid");
    }

    fn user_with_rules(rules: Vec<ProxyByNetworkDto>) -> ProxyUserCredentialsDto {
        ProxyUserCredentialsDto {
            username: "alice".to_string(),
            password: "secret".to_string(),
            proxy_by_network: Some(rules),
            ..Default::default()
        }
    }

    #[test]
    fn prepare_proxy_by_network_canonicalizes_and_deduplicates() {
        let mut user = user_with_rules(vec![ProxyByNetworkDto {
            networks: vec![" 192.168.1.5/16 ".to_string(), "192.168.0.0/16".to_string(), "fd00::1/8".to_string()],
            proxy: ProxyType::Redirect,
        }]);
        user.prepare().expect("prepare");
        let rules = user.proxy_by_network.as_ref().expect("rules");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].networks, vec!["192.168.0.0/16".to_string(), "fd00::/8".to_string()]);
        assert_eq!(rules[0].proxy, ProxyType::Redirect);
        assert!(user.validate().is_ok());
    }

    #[test]
    fn prepare_proxy_by_network_rejects_invalid_network_naming_user_and_value() {
        let mut user = user_with_rules(vec![ProxyByNetworkDto {
            networks: vec!["not-a-cidr".to_string()],
            proxy: ProxyType::Redirect,
        }]);
        let err = user.prepare().expect_err("invalid network must fail");
        let message = err.to_string();
        assert!(message.contains("alice"), "{message}");
        assert!(message.contains("not-a-cidr"), "{message}");
        let err = user.validate().expect_err("validate must fail too");
        assert!(err.to_string().contains("alice"), "{err}");
    }

    #[test]
    fn prepare_proxy_by_network_rejects_plain_address() {
        let mut user = user_with_rules(vec![ProxyByNetworkDto {
            networks: vec!["192.168.1.5".to_string()],
            proxy: ProxyType::Redirect,
        }]);
        let err = user.prepare().expect_err("a plain address is not a CIDR, like allowed_networks");
        assert!(err.to_string().contains("192.168.1.5"), "{err}");
    }

    #[test]
    fn prepare_proxy_by_network_rejects_empty_networks_naming_user() {
        let mut user = user_with_rules(vec![ProxyByNetworkDto { networks: vec![], proxy: ProxyType::Redirect }]);
        let err = user.prepare().expect_err("empty networks must fail");
        assert!(err.to_string().contains("alice"), "{err}");
        assert!(user.validate().is_err());
    }

    #[test]
    fn proxy_by_network_round_trips_and_is_omitted_when_unset() {
        let user = user_with_rules(vec![ProxyByNetworkDto {
            networks: vec!["192.168.0.0/16".to_string()],
            proxy: ProxyType::Redirect,
        }]);
        let json = serde_json::to_string(&user).expect("serialize");
        assert!(
            json.contains("\"proxy_by_network\":[{\"networks\":[\"192.168.0.0/16\"],\"proxy\":\"redirect\"}]"),
            "{json}"
        );
        let parsed: ProxyUserCredentialsDto = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed.proxy_by_network, user.proxy_by_network);

        let bare = ProxyUserCredentialsDto::default();
        assert!(!serde_json::to_string(&bare).expect("serialize bare").contains("proxy_by_network"));
    }

    #[test]
    fn prepare_accepts_music_without_colon() {
        for username in ["music", "musician"] {
            let mut user = ProxyUserCredentialsDto {
                username: username.to_string(),
                password: "secret".to_string(),
                ..Default::default()
            };
            assert!(user.prepare().is_ok(), "{username} must stay allowed");
            assert_eq!(user.username, username);
        }
    }
}
