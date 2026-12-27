use crate::{
    model::WebConfig,
    services::{
        AuthService, ConfigService, EventService, ExpirationsService, FlagsService, MusicService, PlaylistService,
        PluginService, RbacService, SetupService, StatusService, StreamHistoryService, StreamsService, ToastrService,
        TvChannelsService, UserApiService, UserService, WebSocketService,
    },
};
use std::rc::Rc;
use yew::prelude::*;

pub struct Services {
    pub auth: Rc<AuthService>,
    pub user_settings: Rc<crate::services::UserSettingsService>,
    pub config: Rc<ConfigService>,
    pub user: Rc<UserService>,
    pub user_api: Rc<UserApiService>,
    pub status: Rc<StatusService>,
    pub stream_history: Rc<StreamHistoryService>,
    pub streams: Rc<StreamsService>,
    pub event: Rc<EventService>,
    pub playlist: Rc<PlaylistService>,
    pub plugins: Rc<PluginService>,
    pub toastr: Rc<ToastrService>,
    pub websocket: Rc<WebSocketService>,
    pub rbac: Rc<RbacService>,
    pub flags: Rc<FlagsService>,
    pub maintenance: Rc<crate::services::MaintenanceService>,
    pub expirations: Rc<ExpirationsService>,
    pub music: Rc<MusicService>,
    pub tv_channels: Rc<TvChannelsService>,
    pub setup: Rc<SetupService>,
}

impl Services {
    pub fn new(web_config: &WebConfig, flags_service: FlagsService) -> Self {
        let event = Rc::new(EventService::new());
        let auth = Rc::new(AuthService::new(web_config));
        let config = Rc::new(ConfigService::new(web_config, Rc::clone(&auth), Rc::clone(&event)));
        let status = Rc::new(StatusService::new());
        let stream_history = Rc::new(StreamHistoryService::new());
        let streams = Rc::new(StreamsService::new());
        let playlist = Rc::new(PlaylistService::new());
        let plugins = Rc::new(PluginService::new());
        let toastr = Rc::new(ToastrService::new());
        let user = Rc::new(UserService::new(Rc::clone(&event)));
        let user_api = Rc::new(UserApiService::new());
        let websocket = Rc::new(WebSocketService::new(Rc::clone(&status), Rc::clone(&event)));
        let rbac = Rc::new(RbacService::new());
        let flags = Rc::new(flags_service);
        let user_settings = Rc::new(crate::services::UserSettingsService::new());
        let maintenance = Rc::new(crate::services::MaintenanceService::new());
        let expirations = Rc::new(ExpirationsService::new());
        let music = Rc::new(MusicService::new());
        let tv_channels = Rc::new(TvChannelsService::new());
        let setup = Rc::new(SetupService::new());
        Self {
            auth,
            user_settings,
            config,
            user,
            user_api,
            status,
            stream_history,
            streams,
            event,
            playlist,
            plugins,
            toastr,
            websocket,
            rbac,
            flags,
            maintenance,
            expirations,
            music,
            tv_channels,
            setup,
        }
    }
}

impl Services {
    /// A copy of these services with one music service. The admin
    /// music view swaps in its target service and every music
    /// component below it reads from the new context.
    pub fn with_music_service(&self, music: Rc<MusicService>) -> Self {
        Self {
            auth: Rc::clone(&self.auth),
            user_settings: Rc::clone(&self.user_settings),
            config: Rc::clone(&self.config),
            user: Rc::clone(&self.user),
            user_api: Rc::clone(&self.user_api),
            status: Rc::clone(&self.status),
            stream_history: Rc::clone(&self.stream_history),
            streams: Rc::clone(&self.streams),
            event: Rc::clone(&self.event),
            playlist: Rc::clone(&self.playlist),
            plugins: Rc::clone(&self.plugins),
            toastr: Rc::clone(&self.toastr),
            websocket: Rc::clone(&self.websocket),
            rbac: Rc::clone(&self.rbac),
            flags: self.flags.clone(),
            maintenance: Rc::clone(&self.maintenance),
            expirations: Rc::clone(&self.expirations),
            music,
            tv_channels: Rc::clone(&self.tv_channels),
            setup: Rc::clone(&self.setup),
        }
    }
}

impl PartialEq for Services {
    fn eq(&self, _other: &Self) -> bool { true }
}

impl Eq for Services {}

#[derive(PartialEq, Eq, Clone)]
pub struct ServiceContext {
    services: Rc<Services>,
}

impl ServiceContext {
    pub fn new(config: &WebConfig, flags: FlagsService) -> Self {
        Self { services: Rc::new(Services::new(config, flags)) }
    }

    pub fn from_services(services: Rc<Services>) -> Self { Self { services } }

    pub fn services(&self) -> Rc<Services> { self.services.clone() }
}

#[hook]
pub fn use_service_context() -> Rc<Services> {
    use_context::<UseStateHandle<ServiceContext>>().expect("Services context not found").services()
}
