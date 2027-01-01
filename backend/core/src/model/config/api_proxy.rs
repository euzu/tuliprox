use crate::model::{macros, ProxyUserCredentials, TargetUser};
use log::{debug, error};
use shared::{
    foundation::{get_filter, Filter},
    model::{
        ApiProxyConfigDto, ApiProxyServerInfoDto, ClusterFlags, PlayerFeaturesDto, ProxyType, ProxyUserStatus,
        TargetUserDto, UserPlanDto,
    },
    utils::{parse_plan_duration, PlanDuration},
};
use std::{cmp::PartialEq, collections::HashMap, sync::Arc};

const API_USER: &str = "api";
const TEST_USER: &str = "test";

#[derive(Debug, Clone)]
pub struct ApiProxyServerInfo {
    pub name: String,
    pub protocol: String,
    pub host: String,
    pub port: Option<String>,
    pub timezone: String,
    pub message: String,
    pub path: Option<String>,
}

macros::from_impl!(ApiProxyServerInfo);
impl From<&ApiProxyServerInfoDto> for ApiProxyServerInfo {
    fn from(dto: &ApiProxyServerInfoDto) -> Self {
        Self {
            name: dto.name.clone(),
            protocol: dto.protocol.clone(),
            host: dto.host.clone(),
            port: dto.port.clone(),
            timezone: dto.timezone.clone(),
            message: dto.message.clone(),
            path: dto.path.clone(),
        }
    }
}

impl From<&ApiProxyServerInfo> for ApiProxyServerInfoDto {
    fn from(instance: &ApiProxyServerInfo) -> Self {
        Self {
            name: instance.name.clone(),
            protocol: instance.protocol.clone(),
            host: instance.host.clone(),
            port: instance.port.clone(),
            timezone: instance.timezone.clone(),
            message: instance.message.clone(),
            path: instance.path.clone(),
        }
    }
}

impl ApiProxyServerInfo {
    pub fn get_base_url(&self) -> String {
        let base_url = if let Some(port) = self.port.as_ref() {
            format!("{}://{}:{port}", self.protocol, self.host)
        } else {
            format!("{}://{}", self.protocol, self.host)
        };

        match &self.path {
            None => base_url,
            Some(path) => format!("{base_url}/{}", path.trim_matches('/')),
        }
    }
}

#[derive(Debug, Clone)]
pub struct UserPlan {
    pub name: String,
    pub output_clusters: Option<ClusterFlags>,
    pub proxy: Option<ProxyType>,
    pub max_connections: u32,
    pub soft_connections: u16,
    pub filter: Option<String>,
    pub expiry: Option<String>,
    pub status: Option<ProxyUserStatus>,
    pub comment: Option<String>,
    pub player_features: Option<PlayerFeaturesDto>,
    pub t_filter: Option<Arc<Filter>>,
    pub t_expiry_duration: Option<PlanDuration>,
}

macros::from_impl!(UserPlan);
impl From<&UserPlanDto> for UserPlan {
    fn from(dto: &UserPlanDto) -> Self {
        // The DTO prepare() already validated the filter; a failure here means
        // an unprepared DTO, so log and serve without the plan filter.
        let t_filter = dto.filter.as_ref().and_then(|raw| match get_filter(raw, None) {
            Ok(filter) => Some(Arc::new(filter)),
            Err(err) => {
                error!("Invalid filter in user plan {}: {err}", dto.name);
                None
            }
        });
        let expiry = dto.expiry.clone().or_else(|| dto.trial.as_ref().map(|trial| trial.duration.clone()));
        let t_expiry_duration = expiry.as_deref().and_then(|raw| match parse_plan_duration(raw) {
            Ok(duration) => Some(duration),
            Err(err) => {
                error!("Invalid expiry duration '{raw}' in user plan {}: {err}", dto.name);
                None
            }
        });
        Self {
            name: dto.name.clone(),
            output_clusters: dto.output_clusters,
            proxy: dto.proxy,
            max_connections: dto.max_connections,
            soft_connections: dto.soft_connections,
            filter: dto.filter.clone(),
            expiry,
            status: dto.status,
            comment: dto.comment.clone(),
            player_features: dto.player_features.clone(),
            t_filter,
            t_expiry_duration,
        }
    }
}

impl From<&UserPlan> for UserPlanDto {
    fn from(instance: &UserPlan) -> Self {
        Self {
            name: instance.name.clone(),
            output_clusters: instance.output_clusters,
            proxy: instance.proxy,
            max_connections: instance.max_connections,
            soft_connections: instance.soft_connections,
            filter: instance.filter.clone(),
            expiry: instance.expiry.clone(),
            status: instance.status,
            trial: None,
            comment: instance.comment.clone(),
            player_features: instance.player_features.clone(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ApiProxyConfig {
    pub server: Vec<ApiProxyServerInfo>,
    pub plans: Vec<Arc<UserPlan>>,
    pub user: Vec<TargetUser>,
    pub use_user_db: bool,
    /// HTTP status code for auth failures. 0 means default (403).
    pub auth_error_status: u16,
    pub credential_generation: shared::model::CredentialGenerationDto,
    pub templates: Option<Arc<[shared::model::PatternTemplate]>>,
}

macros::from_impl!(ApiProxyConfig);
impl From<&ApiProxyConfigDto> for ApiProxyConfig {
    fn from(dto: &ApiProxyConfigDto) -> Self { Self::from_dto_with_templates(dto, None) }
}

impl ApiProxyConfig {
    pub fn from_dto_with_templates(
        dto: &ApiProxyConfigDto,
        templates: Option<Arc<[shared::model::PatternTemplate]>>,
    ) -> Self {
        // Plans live in plans.yml now and are injected via `set_plans` after load.
        let plan_map: HashMap<String, Arc<UserPlan>> = HashMap::new();
        let user = dto
            .user
            .iter()
            .map(|target_user| TargetUser {
                target: target_user.target.clone(),
                credentials: target_user
                    .credentials
                    .iter()
                    .map(|credentials| {
                        let mut user = ProxyUserCredentials::from(credentials);
                        user.resolve_plan_with_templates(&plan_map, templates.as_deref());
                        Arc::new(user)
                    })
                    .collect(),
            })
            .collect();
        Self {
            server: dto.server.iter().map(ApiProxyServerInfo::from).collect(),
            plans: Vec::new(),
            templates,
            user,
            use_user_db: dto.use_user_db,
            auth_error_status: dto.auth_error_status,
            credential_generation: dto.credential_generation.clone(),
        }
    }
}

impl From<&ApiProxyConfig> for ApiProxyConfigDto {
    fn from(instance: &ApiProxyConfig) -> Self {
        Self {
            server: instance.server.iter().map(ApiProxyServerInfoDto::from).collect(),
            user: instance.user.iter().map(TargetUserDto::from).collect(),
            use_user_db: instance.use_user_db,
            auth_error_status: instance.auth_error_status,
            credential_generation: instance.credential_generation.clone(),
        }
    }
}

impl ApiProxyConfig {
    pub fn set_templates(&mut self, templates: Option<Arc<[shared::model::PatternTemplate]>>) {
        self.templates = templates;
        let mut users = std::mem::take(&mut self.user);
        self.resolve_target_users(&mut users);
        self.user = users;
    }

    pub fn plan_map(&self) -> HashMap<String, Arc<UserPlan>> {
        self.plans.iter().map(|plan| (plan.name.clone(), Arc::clone(plan))).collect()
    }

    /// Replace the plan set (loaded from plans.yml) and re-resolve every user's
    /// inherited capabilities and combined content filter.
    pub fn set_plans(&mut self, plans: Vec<Arc<UserPlan>>) {
        self.plans = plans;
        let plan_map = self.plan_map();
        for target_user in &mut self.user {
            for credentials in &mut target_user.credentials {
                Arc::make_mut(credentials).resolve_plan_with_templates(&plan_map, self.templates.as_deref());
            }
        }
    }

    /// Re-resolve plan capabilities for users loaded outside the DTO path (user db).
    pub fn resolve_target_users(&self, users: &mut [TargetUser]) {
        let plan_map = self.plan_map();
        for target_user in users {
            for credentials in &mut target_user.credentials {
                Arc::make_mut(credentials).resolve_plan_with_templates(&plan_map, self.templates.as_deref());
            }
        }
    }

    pub fn get_target_name(&self, username: &str, password: &str) -> Option<(Arc<ProxyUserCredentials>, String)> {
        for target_user in &self.user {
            if let Some((credentials, target_name)) = target_user.get_target_name(username, password) {
                return Some((Arc::clone(&credentials), target_name.to_string()));
            }
        }
        if log::log_enabled!(log::Level::Debug) && !username.eq(API_USER) {
            debug!("Could not find any target for user {username}");
        }
        None
    }

    pub fn get_target_name_by_token(&self, token: &str) -> Option<(Arc<ProxyUserCredentials>, String)> {
        for target_user in &self.user {
            if let Some((credentials, target_name)) = target_user.get_target_name_by_token(token) {
                return Some((Arc::clone(&credentials), target_name.to_string()));
            }
        }
        None
    }

    pub fn get_user_credentials(&self, username: &str) -> Option<Arc<ProxyUserCredentials>> {
        let result = self
            .user
            .iter()
            .flat_map(|target_user| target_user.credentials.iter())
            .find(|credential| credential.username == username)
            .map(Arc::clone);
        if result.is_none() && (username != TEST_USER && username != API_USER) {
            debug!("Could not find any user credentials for: {username}");
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::{ApiProxyConfig, UserPlan};
    use shared::{
        model::{
            ApiProxyConfigDto, PatternTemplate, ProxyUserCredentialsDto, ProxyUserStatus, TargetUserDto, TemplateValue,
            UserPlanDto,
        },
        utils::PlanDuration,
    };
    use std::sync::Arc;

    #[test]
    fn user_templates_survive_dto_reload_and_recompile_on_change() {
        let raw = r#"Group = "!groups!""#;
        let dto = ApiProxyConfigDto {
            user: vec![TargetUserDto {
                target: "test".to_owned(),
                credentials: vec![ProxyUserCredentialsDto { filter: Some(raw.to_owned()), ..Default::default() }],
            }],
            ..Default::default()
        };
        let mut template = PatternTemplate {
            name: "groups".to_owned(),
            value: TemplateValue::Single("Sports".to_owned()),
            placeholder: String::new(),
        };
        template.prepare();
        let mut config = ApiProxyConfig::from_dto_with_templates(&dto, Some(Arc::from([template.clone()])));
        assert!(!config.user[0].credentials[0].t_has_invalid_filter);
        template.value = TemplateValue::Single("News".to_owned());
        config.set_templates(Some(Arc::from([template])));
        assert_eq!(
            config.user[0].credentials[0].t_filter.as_ref().map(ToString::to_string).as_deref(),
            Some(r#"Group = "News""#)
        );
        let saved = ApiProxyConfigDto::from(&config);
        assert_eq!(saved.user[0].credentials[0].filter.as_deref(), Some(raw));
        let reloaded = ApiProxyConfig::from_dto_with_templates(&saved, config.templates.clone());
        let cloned = config.clone();
        assert!(config.templates.as_ref().zip(cloned.templates.as_ref()).is_some_and(|(a, b)| Arc::ptr_eq(a, b)));
        assert!(config.templates.as_ref().zip(reloaded.templates.as_ref()).is_some_and(|(a, b)| Arc::ptr_eq(a, b)));
        assert_eq!(
            reloaded.user[0].credentials[0].t_filter.as_ref().map(ToString::to_string).as_deref(),
            Some(r#"Group = "News""#)
        );
    }

    #[test]
    fn user_plan_parses_expiry_duration_variants_and_status() {
        let timed = UserPlan::from(&UserPlanDto {
            name: "timed".to_owned(),
            expiry: Some("1y 2M 30m".to_owned()),
            status: Some(ProxyUserStatus::Trial),
            ..Default::default()
        });
        assert_eq!(
            timed.t_expiry_duration,
            Some(PlanDuration::Span { years: 1, months: 2, weeks: 0, days: 0, hours: 0, minutes: 30 })
        );
        assert_eq!(timed.status, Some(ProxyUserStatus::Trial));

        let unlimited = UserPlan::from(&UserPlanDto {
            name: "unlimited".to_owned(),
            expiry: Some("UNLIMITED".to_owned()),
            ..Default::default()
        });
        assert_eq!(unlimited.t_expiry_duration, Some(PlanDuration::Unlimited));
        assert_eq!(unlimited.status, None);

        let invalid = UserPlan::from(&UserPlanDto {
            name: "invalid".to_owned(),
            expiry: Some("60s".to_owned()),
            ..Default::default()
        });
        assert_eq!(invalid.t_expiry_duration, None);
    }
}
