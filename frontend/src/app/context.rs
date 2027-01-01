use crate::{
    app::components::{failover_groups::FailoverGroupsPreselect, InputRow, UserlistPage},
    model::ViewType,
    utils::set_location_hash,
};
use shared::model::{
    ApiProxyConfigDto, AppConfigDto, ConfigTargetDto, PlaylistRequest, ProviderAccountInfoDto, ProxyUserCredentialsDto,
    SearchRequest, StatusCheck, SystemInfo, TargetUserDto, UiPlaylistCategories,
};
use std::{cell::RefCell, rc::Rc};
use yew::{Callback, UseStateHandle};

type SingleSource = (Vec<Rc<InputRow>>, Vec<Rc<ConfigTargetDto>>);

#[derive(Clone, PartialEq)]
pub struct PlaylistContext {
    pub sources: Rc<Option<Rc<Vec<SingleSource>>>>,
    pub revision: Option<String>,
    pub provider_account_info: Option<Rc<Vec<ProviderAccountInfoDto>>>,
}

#[derive(Clone)]
pub struct PlaylistExplorerContext {
    pub playlist: UseStateHandle<Option<Rc<UiPlaylistCategories>>>,
    pub playlist_request: UseStateHandle<Option<PlaylistRequest>>,
    pub error: UseStateHandle<Option<String>>,
    pub target_name: UseStateHandle<Option<String>>,
    pub load_generation: UseStateHandle<u32>,
    /// Whether a changed channel order is open that a change of the source would discard.
    pub channel_order_dirty: Rc<RefCell<bool>>,
}

// Yew 0.22 changed UseStateHandle::PartialEq to compare by handle identity instead of value.
// ContextProvider only propagates when old != new context. With identity-based comparison,
// contexts containing UseStateHandle fields would never propagate value changes.
// Returning false ensures propagation whenever the parent re-renders (which only happens on
// actual state changes), so the overhead is negligible.
impl PartialEq for PlaylistExplorerContext {
    fn eq(&self, _other: &Self) -> bool { false }
}

/// Hands a deep link request to the "Failover groups" page, which takes it over once.
#[derive(Clone)]
pub struct FailoverGroupsNavigation {
    pub pending: UseStateHandle<Option<Rc<FailoverGroupsPreselect>>>,
}

impl PartialEq for FailoverGroupsNavigation {
    fn eq(&self, _other: &Self) -> bool { false }
}

impl FailoverGroupsNavigation {
    pub fn open(&self, preselect: FailoverGroupsPreselect) {
        self.pending.set(Some(Rc::new(preselect)));
        set_location_hash(ViewType::FailoverGroups.as_str());
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TargetUser {
    pub target: String,
    pub credentials: Rc<ProxyUserCredentialsDto>,
}

pub type TargetUserList = Option<Rc<Vec<Rc<TargetUser>>>>;

pub fn api_proxy_users_to_target_users(users: &[TargetUserDto]) -> TargetUserList {
    let mut flat = Vec::new();
    for target_user in users {
        for credentials in &target_user.credentials {
            flat.push(Rc::new(TargetUser {
                target: target_user.target.clone(),
                credentials: Rc::new(credentials.clone()),
            }));
        }
    }
    Some(Rc::new(flat))
}

pub fn target_users_to_api_proxy_users(users: &TargetUserList) -> Vec<TargetUserDto> {
    let mut grouped: Vec<TargetUserDto> = Vec::new();
    if let Some(users) = users {
        for user in users.iter() {
            if let Some(target_group) = grouped.iter_mut().find(|group| group.target == user.target) {
                target_group.credentials.push((*user.credentials).clone());
            } else {
                grouped.push(TargetUserDto {
                    target: user.target.clone(),
                    credentials: vec![(*user.credentials).clone()],
                });
            }
        }
    }
    grouped
}

#[derive(Clone)]
pub struct UserlistContext {
    pub selected_user: UseStateHandle<Option<Rc<TargetUser>>>,
    pub filtered_users: UseStateHandle<TargetUserList>,
    pub users: UseStateHandle<TargetUserList>,
    pub active_page: UseStateHandle<UserlistPage>,
    pub local_mode: bool,
    pub on_users_change: Option<Callback<Vec<TargetUserDto>>>,
}

impl PartialEq for UserlistContext {
    fn eq(&self, _other: &Self) -> bool { false }
}

impl UserlistContext {
    pub fn get_users(&self) -> TargetUserList {
        match &*self.filtered_users {
            Some(filtered) => Some(Rc::clone(filtered)),
            None => (*self.users).clone(),
        }
    }

    pub fn filter(&self, search_req: &SearchRequest) {
        match search_req {
            SearchRequest::Clear => {
                self.filtered_users.set(None);
            }
            SearchRequest::Text(text, search_fields) => {
                let text_lc = text.to_lowercase();
                let filter_username = search_fields.as_ref().is_none_or(|f| f.iter().any(|s| s == "username"));
                let filter_server = search_fields.as_ref().is_none_or(|f| f.iter().any(|s| s == "server"));
                let filter_playlist = search_fields.as_ref().is_none_or(|f| f.iter().any(|s| s == "playlist"));
                let filtered = self
                    .users
                    .as_ref()
                    .into_iter()
                    .flat_map(|rc_vec| rc_vec.iter())
                    .filter(|&user_rc| {
                        let user = &**user_rc;
                        let mut matched = false;
                        if filter_username {
                            matched = user.credentials.username.contains(&text_lc);
                        }
                        if !matched && filter_server {
                            matched = user.credentials.server.as_ref().is_some_and(|s| s.contains(&text_lc));
                        }
                        if !matched && filter_playlist {
                            matched = user.target.contains(&text_lc);
                        }
                        matched
                    })
                    .cloned()
                    .collect::<Vec<Rc<TargetUser>>>();
                self.filtered_users.set(Some(Rc::new(filtered)));
            }
            SearchRequest::Regexp(text, search_fields) => {
                if let Ok(regex) = shared::model::REGEX_CACHE.get_or_compile(text) {
                    let filter_username = search_fields.as_ref().is_none_or(|f| f.iter().any(|s| s == "username"));
                    let filter_server = search_fields.as_ref().is_none_or(|f| f.iter().any(|s| s == "server"));
                    let filter_playlist = search_fields.as_ref().is_none_or(|f| f.iter().any(|s| s == "playlist"));
                    let filtered = self
                        .users
                        .as_ref()
                        .into_iter()
                        .flat_map(|rc_vec| rc_vec.iter())
                        .filter(|&user_rc| {
                            let user = &**user_rc;
                            let mut matched = false;
                            if filter_username {
                                matched = regex.is_match(&user.credentials.username);
                            }
                            if !matched && filter_server {
                                matched = user.credentials.server.as_ref().is_some_and(|s| regex.is_match(s));
                            }
                            if !matched && filter_playlist {
                                matched = regex.is_match(&user.target);
                            }
                            matched
                        })
                        .cloned()
                        .collect::<Vec<Rc<TargetUser>>>();
                    self.filtered_users.set(Some(Rc::new(filtered)));
                } else {
                    self.filtered_users.set(None);
                }
            }
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct ConfigContext {
    pub config: Option<Rc<AppConfigDto>>,
    pub api_proxy: Option<Rc<ApiProxyConfigDto>>,
}

#[derive(Clone, PartialEq)]
pub struct StatusContext {
    pub status: Option<Rc<StatusCheck>>,
    pub system_info: Option<Rc<SystemInfo>>,
}
