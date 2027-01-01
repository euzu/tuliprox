use crate::{
    app::{
        components::{
            can_read_any_job_lane,
            config::{ConfigView, PlansView},
            failover_groups::FailoverGroupsView,
            is_plugin_route,
            loading_indicator::BusyIndicator,
            map_sources_to_playlist_rows,
            mappings::{MappingsView, TemplatesView},
            recording::{RecordingLibraryView, RecordingRulesView},
            theme::Theme,
            web_player::WebPlayerUserChoice,
            AppIcon, DashboardView, EpgView, ErrorBoundary, HealthBanner, IconButton, JobsView, LanguagePicker,
            LogsView, MetadataQueueView, NoAccess, Panel, ParticleFlowBackground, PlaylistExplorerView,
            PlaylistSettingsView, PlaylistStatsView, PlaylistUpdateView, PluginMenuPage, PluginUiProvider, PluginsView,
            RbacView, Setup, Sidebar, SourceEditor, StatsView, StreamHistoryView, StreamsView, ThemePicker, ToastrView,
            TvChannelsView, UserlistView, WebsocketStatus,
        },
        context::{ConfigContext, FailoverGroupsNavigation, PlaylistContext, StatusContext},
    },
    hooks::{use_server_status, use_service_context, Services},
    html_if,
    i18n::use_translation,
    model::{EventMessage, ViewType},
    provider::DialogProvider,
    services::{FlagsLoadState, ToastCloseMode, ToastOptions},
    utils::{
        get_location_hash, get_session_storage_item, remove_session_storage_item, set_location_hash,
        set_session_storage_item,
    },
};
use gloo_timers::future::TimeoutFuture;
use log::error;
use shared::{
    model::{
        permission::{Permission, PERM_ALL},
        ApiProxyConfigDto, AppConfigDto, ConfigType, LibraryScanSummaryStatus, PlaylistUpdateState,
        ProviderAccountInfoDto, StatusCheck, SystemInfo,
    },
    utils::Internable,
};
use std::{cell::Cell, future, rc::Rc, str::FromStr, sync::Arc};
use wasm_bindgen::{closure::Closure, JsCast};
use web_sys::window;
use yew::{platform::spawn_local, prelude::*, suspense::use_future};

/// How long the note about a changed configuration stays. It comes without a click, so it stays longer.
const CONFIG_CHANGE_TOAST_MS: u32 = 15_000;
const LAST_HOME_VIEW_STORAGE_KEY: &str = "tp_last_home_view";
/// The panel of a plugin menu page; it is shown while a `#plugin/...` route is active.
const PLUGIN_PAGE_PANEL: &str = "plugin_page";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HomeViewAccess {
    setup_mode: bool,
    show_streams_page: bool,
    show_stream_history: bool,
    show_recording: bool,
    can_read_system_status: bool,
    can_read_config: bool,
    can_read_users: bool,
    can_write_users: bool,
    can_read_sources: bool,
    can_write_playlist: bool,
    can_read_playlist: bool,
    can_read_epg: bool,
    can_read_recordings: bool,
    can_read_job_lanes: bool,
    is_admin: bool,
    can_watch_as_user: bool,
}

fn configured_home_fallback(landing_page: ViewType, combine_views_stats_streams: bool) -> ViewType {
    if combine_views_stats_streams && landing_page == ViewType::Streams {
        ViewType::Stats
    } else {
        landing_page
    }
}

fn configured_last_home_view(last_home_view: ViewType, combine_views_stats_streams: bool) -> ViewType {
    configured_home_fallback(last_home_view, combine_views_stats_streams)
}

fn normalize_requested_home_view(view: ViewType, access: HomeViewAccess) -> ViewType {
    if !access.show_streams_page && view == ViewType::Streams {
        ViewType::Stats
    } else {
        view
    }
}

fn is_allowed_home_view(view: ViewType, access: HomeViewAccess) -> bool {
    if access.setup_mode {
        return view == ViewType::Config;
    }

    match normalize_requested_home_view(view, access) {
        ViewType::Dashboard => true,
        ViewType::Stats => access.can_read_system_status,
        ViewType::Logs => access.can_read_system_status,
        ViewType::Jobs => access.can_read_job_lanes,
        ViewType::StreamHistory => access.show_stream_history && access.can_read_system_status,
        ViewType::Streams => access.show_streams_page && access.can_read_system_status,
        ViewType::TvChannels => super::sidebar::TV_CHANNELS_ENABLED && access.can_read_system_status,
        ViewType::Users => access.can_read_users || access.can_write_users,
        ViewType::Plans => access.can_read_config,
        ViewType::Config => access.can_read_config,
        ViewType::Mappings | ViewType::Templates => access.can_read_config,
        ViewType::SourceEditor => access.can_read_sources,
        ViewType::PlaylistUpdate => access.can_write_playlist,
        ViewType::PlaylistStats => access.can_read_playlist,
        ViewType::PlaylistSettings => access.can_read_sources || access.can_read_playlist,
        ViewType::PlaylistExplorer => access.can_read_playlist,
        ViewType::MetadataQueue => access.can_read_playlist,
        ViewType::PlaylistEpg => access.can_read_epg,
        ViewType::FailoverGroups => access.can_read_playlist,
        ViewType::Rbac => access.is_admin,
        ViewType::WebPlayer => access.can_watch_as_user,
        ViewType::Plugins => access.can_read_system_status,
        ViewType::RecordingLibrary | ViewType::RecordingRules | ViewType::RecordingRuleForm => {
            access.show_recording && access.can_read_recordings
        }
    }
}

fn first_allowed_home_view(access: HomeViewAccess) -> ViewType {
    [
        ViewType::Dashboard,
        ViewType::Stats,
        ViewType::Streams,
        ViewType::TvChannels,
        ViewType::Logs,
        ViewType::Jobs,
        ViewType::StreamHistory,
        ViewType::Config,
        ViewType::Users,
        ViewType::Plans,
        ViewType::Mappings,
        ViewType::Templates,
        ViewType::SourceEditor,
        ViewType::PlaylistUpdate,
        ViewType::PlaylistStats,
        ViewType::PlaylistSettings,
        ViewType::PlaylistExplorer,
        ViewType::MetadataQueue,
        ViewType::PlaylistEpg,
        ViewType::FailoverGroups,
        ViewType::Rbac,
        ViewType::WebPlayer,
        ViewType::Plugins,
        ViewType::RecordingLibrary,
        ViewType::RecordingRules,
    ]
    .into_iter()
    .map(|view| normalize_requested_home_view(view, access))
    .find(|view| is_allowed_home_view(*view, access))
    .unwrap_or(ViewType::Dashboard)
}

fn resolve_home_view(requested: Option<ViewType>, fallback: ViewType, access: HomeViewAccess) -> ViewType {
    if access.setup_mode {
        return ViewType::Config;
    }

    requested
        .map(|view| normalize_requested_home_view(view, access))
        .filter(|view| is_allowed_home_view(*view, access))
        .or_else(|| {
            let fallback = normalize_requested_home_view(fallback, access);
            is_allowed_home_view(fallback, access).then_some(fallback)
        })
        .unwrap_or_else(|| first_allowed_home_view(access))
}

fn resolve_visible_home_view(
    requested: Option<ViewType>,
    configured_landing_page: Option<Option<ViewType>>,
    last_home_view: Option<ViewType>,
    access: HomeViewAccess,
) -> Option<ViewType> {
    if access.setup_mode {
        return Some(ViewType::Config);
    }

    if let Some(view) = requested {
        return Some(resolve_home_view(Some(view), ViewType::Dashboard, access));
    }

    match configured_landing_page {
        None => None,
        Some(Some(fallback)) => Some(resolve_home_view(None, fallback, access)),
        Some(None) => Some(resolve_home_view(last_home_view, first_allowed_home_view(access), access)),
    }
}

fn refresh_provider_account_info(services: &Services) {
    let config = Rc::clone(&services.config);
    wasm_bindgen_futures::spawn_local(async move {
        let _ = config.get_provider_account_info().await;
    });
}

#[component]
pub fn Home() -> Html {
    let services = use_service_context();
    let setup_mode = services.config.ui_config.setup_mode;
    let translate = use_translation();
    let config = use_state(|| None::<Rc<AppConfigDto>>);
    let api_proxy_config = use_state(|| None::<Rc<ApiProxyConfigDto>>);
    let provider_account_info = use_state(|| None::<Rc<Vec<ProviderAccountInfoDto>>>);
    let status = use_state(|| None::<Rc<StatusCheck>>);
    let system_info = use_state(|| None::<Rc<SystemInfo>>);
    let view_visible = use_state(|| {
        if setup_mode {
            Some(ViewType::Config)
        } else {
            get_location_hash().and_then(|hash| ViewType::from_str(&hash).ok())
        }
    });
    let failover_groups_pending = use_state(|| None);
    let theme = use_state(Theme::get_current_theme);
    let force_update = use_force_update();
    // A plugin menu page is addressed by `#plugin/{id}/{element}`, which is no `ViewType`.
    let plugin_route = use_state(|| get_location_hash().filter(|hash| is_plugin_route(hash)));

    let handle_theme_select = {
        let set_theme = theme.clone();
        Callback::from(move |new_theme: Theme| {
            new_theme.switch_theme();
            set_theme.set(new_theme);
        })
    };

    let handle_logout = {
        let services_ctx = services.clone();
        Callback::from(move |_| services_ctx.auth.logout())
    };

    let handle_view_change_sidebar = {
        let view_vis = view_visible.clone();
        let plugin_route = plugin_route.clone();
        Callback::from(move |view: ViewType| {
            set_location_hash(view.as_str());
            plugin_route.set(None);
            view_vis.set(Some(view));
        })
    };

    let handle_plugin_route_sidebar = {
        let plugin_route = plugin_route.clone();
        Callback::from(move |route: String| {
            set_location_hash(&route);
            plugin_route.set(Some(route));
        })
    };

    {
        let services_ctx = services.clone();
        let translate_clone = translate.clone();
        use_effect_with((), move |()| {
            let services_ctx = services_ctx.clone();
            let services_ctx_clone = services_ctx.clone();
            let translate_clone = translate_clone.clone();
            let subid = services_ctx.event.subscribe(move |msg| match msg {
                EventMessage::ServerError(msg) => {
                    services_ctx_clone.toastr.error(msg);
                }
                EventMessage::ConfigChange(config_type) => {
                    if !services_ctx_clone.event.is_config_change_message_blocked() {
                        services_ctx_clone.toastr.warning_with_options(
                            format!("{}: {config_type}", translate_clone.t("MESSAGES.CONFIG_CHANGED")),
                            ToastOptions { close_mode: ToastCloseMode::Countdown(CONFIG_CHANGE_TOAST_MS) },
                        );
                    }
                    if !setup_mode
                        && matches!(config_type, ConfigType::Sources | ConfigType::Mapping | ConfigType::Template)
                    {
                        let services = services_ctx_clone.clone();
                        wasm_bindgen_futures::spawn_local(async move {
                            services.config.get_server_config().await;
                        });
                    }
                }
                EventMessage::WebSocketStatus(true) if !setup_mode => {
                    let services = services_ctx_clone.clone();
                    wasm_bindgen_futures::spawn_local(async move {
                        services.config.get_server_config().await;
                    });
                }
                EventMessage::PlaylistUpdate(update) => match update.state {
                    PlaylistUpdateState::Success => {
                        services_ctx_clone.toastr.success(translate_clone.t("MESSAGES.PLAYLIST_UPDATE.SUCCESS_FINISH"));
                        if !setup_mode {
                            refresh_provider_account_info(&services_ctx_clone);
                        }
                    }
                    PlaylistUpdateState::Failure => {
                        services_ctx_clone.toastr.error(translate_clone.t("MESSAGES.PLAYLIST_UPDATE.FAIL_FINISH"));
                        if !setup_mode {
                            refresh_provider_account_info(&services_ctx_clone);
                        }
                    }
                    PlaylistUpdateState::Partial => {
                        services_ctx_clone.toastr.warning(translate_clone.t("MESSAGES.PLAYLIST_UPDATE.PARTIAL_FINISH"));
                        if !setup_mode {
                            refresh_provider_account_info(&services_ctx_clone);
                        }
                    }
                },
                EventMessage::LibraryScanProgress(progress) => match progress.summary.status {
                    LibraryScanSummaryStatus::Success => services_ctx_clone.toastr.success(progress.summary.message),
                    LibraryScanSummaryStatus::Error => services_ctx_clone.toastr.error(progress.summary.message),
                },
                _ => {}
            });
            move || services_ctx.event.unsubscribe(subid)
        });
    }

    let can_read_system_status = services.auth.has_permission(Permission::SystemRead);
    let can_read_config = services.auth.has_permission(Permission::ConfigRead);
    let can_read_users = services.auth.has_permission(Permission::UserRead);
    let can_write_users = services.auth.has_permission(Permission::UserWrite);
    let can_read_sources = services.auth.has_permission(Permission::SourceRead);
    let can_write_playlist = services.auth.has_permission(Permission::PlaylistWrite);
    let can_read_playlist = services.auth.has_permission(Permission::PlaylistRead);
    let can_read_epg = services.auth.has_permission(Permission::EpgRead);
    let can_read_recordings = services.auth.has_permission(Permission::RecordingRead);
    let can_read_job_lanes = can_read_any_job_lane(&services.auth);
    let is_admin = services.auth.is_admin();
    let _ = use_server_status(status.clone(), system_info.clone(), !setup_mode && can_read_system_status);

    {
        // first register for config update
        let services_ctx = services.clone();
        let config_state = config.clone();
        let _ = use_future(|| async move {
            services_ctx
                .config
                .config_subscribe(&mut |cfg| {
                    config_state.set(cfg.clone());
                    future::ready(())
                })
                .await;
        });

        let services_ctx = services.clone();
        let api_proxy_config_state = api_proxy_config.clone();
        let _ = use_future(|| async move {
            services_ctx
                .config
                .api_proxy_config_subscribe(&mut |cfg| {
                    api_proxy_config_state.set(cfg.clone());
                    future::ready(())
                })
                .await;
        });

        let services_ctx = services.clone();
        let provider_account_info_state = provider_account_info.clone();
        let _ = use_future(|| async move {
            services_ctx
                .config
                .provider_account_info_subscribe(&mut |info| {
                    provider_account_info_state.set(info.clone());
                    future::ready(())
                })
                .await;
        });
    }

    {
        let services_ctx = services.clone();
        let _ = use_future(|| async move {
            let _cfg = services_ctx.config.get_server_config().await;
        });
    }

    let sources = use_memo((*config).clone(), |config_ctx| {
        config_ctx.as_ref().map(|cfg| map_sources_to_playlist_rows(&cfg.sources))
    });

    let config_context = ConfigContext { config: (*config).clone(), api_proxy: (*api_proxy_config).clone() };

    let status_context = StatusContext { status: (*status).clone(), system_info: (*system_info).clone() };
    let playlist_context = PlaylistContext {
        sources: sources.clone(),
        revision: config.as_ref().and_then(|cfg| services.config.playlist_scope_for(cfg)),
        provider_account_info: (*provider_account_info).clone(),
    };

    // combine_views_stats_streams=true means embed streams in stats (no separate page), so show_streams_page = !combine_views_stats_streams.
    // The default unwrap_or(true) correctly preserves backward compatibility (separate pages by default).
    let (show_streams_page, show_stream_history, show_recording) =
        config_context.config.as_ref().map_or((true, false, false), |app_cfg| {
            (
                app_cfg.config.web_ui.as_ref().is_none_or(|web_ui| !web_ui.combine_views_stats_streams),
                app_cfg.is_stream_history_enabled(),
                app_cfg.is_recording_enabled(),
            )
        });
    let home_access = HomeViewAccess {
        setup_mode,
        show_streams_page,
        show_stream_history,
        show_recording,
        can_read_system_status,
        can_read_config,
        can_read_users,
        can_write_users,
        can_read_sources,
        can_write_playlist,
        can_read_playlist,
        can_read_epg,
        can_read_recordings,
        can_read_job_lanes,
        is_admin,
        can_watch_as_user: services.auth.is_signed_in_admin(),
    };
    let configured_landing_page = config_context.config.as_ref().map(|app_cfg| {
        app_cfg.config.web_ui.as_ref().and_then(|web_ui| {
            web_ui
                .landing_page
                .map(|landing_page| configured_home_fallback(landing_page, web_ui.combine_views_stats_streams))
        })
    });
    let stored_last_home_view = config_context.config.as_ref().and_then(|app_cfg| {
        let combine_views_stats_streams =
            app_cfg.config.web_ui.as_ref().is_some_and(|web_ui| web_ui.combine_views_stats_streams);
        get_session_storage_item(LAST_HOME_VIEW_STORAGE_KEY)
            .and_then(|hash| ViewType::from_str(&hash).ok())
            .map(|view| configured_last_home_view(view, combine_views_stats_streams))
    });

    //<div class={"app-header__toolbar"}><select onchange={handle_language} defaultValue={i18next.language}>{services.config().getUiConfig().languages.map(l => <option key={l} value={l}>{l}</option>)}</select></div>

    let geoip_enabled = config.as_ref().is_some_and(|cfg| cfg.config.is_geoip_enabled());

    {
        let flags_service = services.flags.clone();
        let flags_loaded = force_update.clone();
        use_effect_with(geoip_enabled, move |geoip_enabled| {
            let cancelled = Rc::new(Cell::new(false));
            if *geoip_enabled {
                let flags_service = flags_service.clone();
                let flags_loaded = flags_loaded.clone();
                let cancelled = cancelled.clone();
                spawn_local(async move {
                    while !cancelled.get() && !flags_service.is_loaded() {
                        match flags_service.ensure_loaded_from_assets().await {
                            Ok(FlagsLoadState::Loaded) => {
                                flags_loaded.force_update();
                                break;
                            }
                            Ok(FlagsLoadState::InProgress) => {
                                TimeoutFuture::new(250).await;
                            }
                            Err(err) => {
                                error!("Failed to load flags {err}");
                                TimeoutFuture::new(5000).await;
                            }
                        }
                    }
                    if flags_service.is_loaded() && !cancelled.get() {
                        flags_loaded.force_update();
                    }
                });
            } else {
                flags_loaded.force_update();
            }
            move || cancelled.set(true)
        });
    }

    {
        use_effect_with(
            (*view_visible, configured_landing_page, stored_last_home_view, home_access),
            move |(current, configured_landing_page, stored_last_home_view, access)| {
                // A plugin page keeps its own hash; only readers of the system may open one.
                let on_plugin_page =
                    can_read_system_status && get_location_hash().is_some_and(|hash| is_plugin_route(&hash));
                if !setup_mode && !on_plugin_page {
                    if let Some(resolved) =
                        resolve_visible_home_view(*current, *configured_landing_page, *stored_last_home_view, *access)
                    {
                        let want = resolved.as_str();
                        if get_location_hash().as_deref() != Some(want) {
                            set_location_hash(want);
                        }
                    }
                }
                || ()
            },
        );
    }

    {
        let view_vis = view_visible.clone();
        let plugin_route = plugin_route.clone();
        use_effect_with(
            (configured_landing_page, stored_last_home_view, home_access),
            move |(configured_landing_page, stored_last_home_view, access)| {
                let configured_landing_page = *configured_landing_page;
                let stored_last_home_view = *stored_last_home_view;
                let access = *access;
                let closure = Closure::<dyn FnMut(Event)>::wrap(Box::new(move |_event: Event| {
                    plugin_route.set(get_location_hash().filter(|hash| is_plugin_route(hash)));
                    let requested = get_location_hash().and_then(|hash| ViewType::from_str(&hash).ok());
                    let resolved =
                        resolve_visible_home_view(requested, configured_landing_page, stored_last_home_view, access);
                    view_vis.set(resolved);
                }));
                let win = window();
                if let Some(win) = win.as_ref() {
                    if win.add_event_listener_with_callback("hashchange", closure.as_ref().unchecked_ref()).is_err() {
                        error!("failed to register hashchange listener");
                    }
                }
                move || {
                    if let Some(win) = window() {
                        let _ = win.remove_event_listener_with_callback("hashchange", closure.as_ref().unchecked_ref());
                    }
                }
            },
        );
    }

    {
        let view_vis = view_visible.clone();
        use_effect_with(
            (configured_landing_page, stored_last_home_view, home_access),
            move |(configured_landing_page, stored_last_home_view, access)| {
                let current = *view_vis;
                let resolved =
                    resolve_visible_home_view(current, *configured_landing_page, *stored_last_home_view, *access);
                if current != resolved {
                    view_vis.set(resolved);
                }
                || ()
            },
        );
    }

    {
        use_effect_with((configured_landing_page, *view_visible), move |(configured_landing_page, view_visible)| {
            match configured_landing_page {
                Some(None) => {
                    if let Some(view) = view_visible {
                        set_session_storage_item(LAST_HOME_VIEW_STORAGE_KEY, view.as_str());
                    }
                }
                Some(Some(_)) => remove_session_storage_item(LAST_HOME_VIEW_STORAGE_KEY),
                None => {}
            }
            || ()
        });
    }

    if config.is_none() {
        return html! {};
    }

    // Check if non-admin user has any permissions at all
    let has_any_permission = services.auth.has_any_permissions(PERM_ALL);

    if !has_any_permission && !setup_mode {
        return html! {
            <div class="tp__app">
                <div class="tp__app-main">
                    <div class="tp__app-main__header tp__app-header">
                        <div class="tp__app-main__header-left">
                        {
                            if let Some(ref title) = services.config.ui_config.app_title {
                                 html! { <span class="tp__app-title">{ title }</span> }
                            } else {
                                html! { <AppIcon name="AppTitle" /> }
                            }
                        }
                        </div>
                        <div class={"tp__app-header-toolbar"}>
                            <LanguagePicker />
                            <ThemePicker theme={*theme} on_select={handle_theme_select.clone()} />
                            <IconButton name="Logout" icon="Logout" onclick={handle_logout.clone()} />
                        </div>
                    </div>
                    <div class="tp__app-main__body">
                        <NoAccess />
                    </div>
                </div>
            </div>
        };
    }

    let resolved_view =
        resolve_visible_home_view(*view_visible, configured_landing_page, stored_last_home_view, home_access)
            .unwrap_or(ViewType::Dashboard);
    let view_page = if plugin_route.is_some() && can_read_system_status {
        Arc::<str>::from(PLUGIN_PAGE_PANEL)
    } else {
        resolved_view.intern()
    };
    let failover_groups_navigation = FailoverGroupsNavigation { pending: failover_groups_pending };
    html! {
        <ContextProvider<ConfigContext> context={config_context}>
        <ContextProvider<StatusContext> context={status_context}>
        <ContextProvider<PlaylistContext> context={playlist_context}>
        <PluginUiProvider>
        <ContextProvider<FailoverGroupsNavigation> context={failover_groups_navigation}>
        <DialogProvider>
            <ToastrView />
            <div class="tp__app">
               <BusyIndicator />
               { if setup_mode {
                    html! {}
                 } else {
                    html! { <Sidebar active_page={resolved_view} onview={handle_view_change_sidebar} show_streams_page={show_streams_page} show_stream_history={show_stream_history} show_recording={show_recording} onplugin={handle_plugin_route_sidebar} active_plugin={(*plugin_route).clone().filter(|_| can_read_system_status)}/> }
                 }
               }

              <div class="tp__app-main">
                    <div class="tp__app-main__header tp__app-header">
                      <div class="tp__app-main__header-left">
                        {
                            if let Some(ref title) = services.config.ui_config.app_title {
                                 html! { <span class="tp__app-title">{ title }</span> }
                            } else {
                                html! { <AppIcon name="AppTitle" /> }
                            }
                        }
                        </div>
                        {
                            if setup_mode {
                                html! {}
                            } else {
                                html! {
                                    <div class={"tp__app-header-toolbar"}>
                                        { html_if!(can_read_system_status, { <HealthBanner/> }) }
                                        <WebsocketStatus/>
                                        <LanguagePicker />
                                        <ThemePicker theme={*theme} on_select={handle_theme_select} />
                                        <IconButton name="Logout" icon="Logout" onclick={handle_logout} />
                                    </div>
                                }
                            }
                        }
                    </div>
                    <div class="tp__app-main__body">
                      { html_if!(setup_mode, { <ParticleFlowBackground /> }) }

                       { html_if!(setup_mode || can_read_config, {
                       <Panel class="tp__full-width" value={ViewType::Config.intern()} active={view_page.clone()}>
                          {
                              if setup_mode {
                                  html! { <Setup/> }
                              } else {
                                  html! {
                                      <ErrorBoundary name={translate.t("LABEL.CONFIG")}>
                                          <ConfigView/>
                                      </ErrorBoundary>
                                  }
                              }
                          }
                       </Panel>
                       })}
                       {
                            if setup_mode {
                                html! {}
                            } else {
                                html! {
                                    <>
                                       <Panel class="tp__full-width" value={ViewType::Dashboard.intern()} active={view_page.clone()}>
                                        <ErrorBoundary name={translate.t("LABEL.DASHBOARD")}>
                                          <DashboardView/>
                                        </ErrorBoundary>
                                       </Panel>
                                       { html_if!(can_read_system_status, {
                                       <Panel class="tp__full-width" value={ViewType::Stats.intern()} active={view_page.clone()}>
                                        <ErrorBoundary name={translate.t("LABEL.STATS")}>
                                          <StatsView show_streams={!show_streams_page}/>
                                        </ErrorBoundary>
                                       </Panel>
                                       })}
                                        { html_if!(show_streams_page && can_read_system_status, {
                                                   <Panel class="tp__full-width" value={ViewType::Streams.intern()} active={view_page.clone()}>
                                              <ErrorBoundary name={translate.t("LABEL.STREAMS")}>
                                                <StreamsView embedded={false}/>
                                              </ErrorBoundary>
                                            </Panel>
                                        })}
                                        { html_if!(can_read_system_status && super::sidebar::TV_CHANNELS_ENABLED, {
                                            <Panel class="tp__full-width" value={ViewType::TvChannels.intern()} active={view_page.clone()}>
                                              <ErrorBoundary name={translate.t("LABEL.TV_CHANNELS")}>
                                                <TvChannelsView active={view_page == ViewType::TvChannels.intern()} />
                                              </ErrorBoundary>
                                            </Panel>
                                        })}
                                        { html_if!(can_read_system_status, {
                                            <Panel class="tp__full-width tp__full-height" value={ViewType::Logs.intern()} active={view_page.clone()}>
                                                <ErrorBoundary name={translate.t("LABEL.LOGS")}>
                                                  <LogsView active={view_page == ViewType::Logs.intern()}/>
                                                </ErrorBoundary>
                                            </Panel>
                                        })}
                                        { html_if!(can_read_job_lanes, {
                                            <Panel class="tp__full-width" value={ViewType::Jobs.intern()} active={view_page.clone()}>
                                                <ErrorBoundary name={translate.t("LABEL.JOBS")}>
                                                  // Mounted only while open: every lane panel polls while it is shown.
                                                  { html_if!(view_page == ViewType::Jobs.intern(), { <JobsView /> }) }
                                                </ErrorBoundary>
                                            </Panel>
                                        })}
                                        { html_if!(can_read_system_status, {
                                            <Panel class="tp__full-width" value={ViewType::Plugins.intern()} active={view_page.clone()}>
                                                <ErrorBoundary name={translate.t("LABEL.PLUGINS")}>
                                                  // Mounted only while open, so the list loads when the page is shown.
                                                  { html_if!(view_page == ViewType::Plugins.intern(), { <PluginsView /> }) }
                                                </ErrorBoundary>
                                            </Panel>
                                        })}
                                        { html_if!(can_read_system_status, {
                                            <Panel class="tp__full-width" value={Arc::<str>::from(PLUGIN_PAGE_PANEL)} active={view_page.clone()}>
                                                <ErrorBoundary name={translate.t("LABEL.PLUGINS")}>
                                                  // Mounted only while a plugin page is open, so its frame is gone when you leave.
                                                  { if let Some(route) = (*plugin_route).clone() {
                                                      html! { <PluginMenuPage route={route} /> }
                                                  } else {
                                                      html! {}
                                                  } }
                                                </ErrorBoundary>
                                            </Panel>
                                        })}
                                        { html_if!(can_read_system_status && show_stream_history, {
                                            <Panel class="tp__full-width" value={ViewType::StreamHistory.intern()} active={view_page.clone()}>
                                                <ErrorBoundary name={translate.t("LABEL.STREAM_HISTORY")}>
                                                  <StreamHistoryView active={view_page == ViewType::StreamHistory.intern()}/>
                                                </ErrorBoundary>
                                            </Panel>
                                        })}
                                       { html_if!(can_read_users || can_write_users, {
                                       <Panel class="tp__full-width" value={ViewType::Users.intern()} active={view_page.clone()}>
                                          <ErrorBoundary name={translate.t("LABEL.USER")}>
                                            <UserlistView/>
                                          </ErrorBoundary>
                                       </Panel>
                                       })}
                                       { html_if!(can_read_config, {
                                       <Panel class="tp__full-width" value={ViewType::Plans.intern()} active={view_page.clone()}>
                                          <ErrorBoundary name={translate.t("LABEL.PLANS")}>
                                            <PlansView/>
                                          </ErrorBoundary>
                                       </Panel>
                                       })}
                                       { html_if!(can_read_config, {
                                       <Panel class="tp__full-width tp__full-height" value={ViewType::Mappings.intern()} active={view_page.clone()}>
                                          <ErrorBoundary name={translate.t("LABEL.MAPPINGS")}>
                                            <MappingsView/>
                                          </ErrorBoundary>
                                       </Panel>
                                       })}
                                       { html_if!(can_read_config, {
                                       <Panel class="tp__full-width tp__full-height" value={ViewType::Templates.intern()} active={view_page.clone()}>
                                          <ErrorBoundary name={translate.t("LABEL.TEMPLATES")}>
                                            <TemplatesView/>
                                          </ErrorBoundary>
                                       </Panel>
                                       })}
                                        { html_if!(can_read_sources, {
                                        <Panel class="tp__full-width tp__full-height" value={ViewType::SourceEditor.intern()} active={view_page.clone()}>
                                           <ErrorBoundary name={translate.t("LABEL.SOURCE_EDITOR")}>
                                             <SourceEditor/>
                                           </ErrorBoundary>
                                        </Panel>
                                        })}
                                       { html_if!(can_write_playlist, {
                                       <Panel class="tp__full-width" value={ViewType::PlaylistUpdate.intern()} active={view_page.clone()}>
                                         <ErrorBoundary name={translate.t("LABEL.UPDATE")}>
                                           <PlaylistUpdateView/>
                                         </ErrorBoundary>
                                       </Panel>
                                       })}
                                       { html_if!(can_read_playlist, {
                                       <Panel class="tp__full-width" value={ViewType::PlaylistStats.intern()} active={view_page.clone()}>
                                         <ErrorBoundary name={translate.t("LABEL.PLAYLIST_STATS")}>
                                           <PlaylistStatsView/>
                                         </ErrorBoundary>
                                       </Panel>
                                       })}
                                       { html_if!(can_read_sources || can_read_playlist, {
                                       <Panel class="tp__full-width" value={ViewType::PlaylistSettings.intern()} active={view_page.clone()}>
                                         <ErrorBoundary name={translate.t("LABEL.PLAYLIST")}>
                                           <PlaylistSettingsView/>
                                         </ErrorBoundary>
                                       </Panel>
                                       })}
                                       { html_if!(can_read_playlist, {
                                       <Panel class="tp__full-width" value={ViewType::PlaylistExplorer.intern()} active={view_page.clone()}>
                                         <ErrorBoundary name={translate.t("LABEL.VIEW_TYPE_PLAYLIST_EXPLORER")}>
                                           <PlaylistExplorerView/>
                                         </ErrorBoundary>
                                       </Panel>
                                       })}
                                       { html_if!(is_admin, {
                                       <Panel class="tp__full-width" value={ViewType::WebPlayer.intern()} active={view_page.clone()}>
                                         <ErrorBoundary name={translate.t("LABEL.WEB_PLAYER")}>
                                           { html_if!(view_page == ViewType::WebPlayer.intern(), {
                                             <WebPlayerUserChoice/>
                                           })}
                                         </ErrorBoundary>
                                       </Panel>
                                       })}
                                       { html_if!(can_read_playlist, {
                                       <Panel class="tp__full-width" value={ViewType::FailoverGroups.intern()} active={view_page.clone()}>
                                         <ErrorBoundary name={translate.t("LABEL.FAILOVER_GROUPS")}>
                                           { html_if!(view_page == ViewType::FailoverGroups.intern(), {
                                             <FailoverGroupsView/>
                                           })}
                                         </ErrorBoundary>
                                       </Panel>
                                       })}
                                       { html_if!(can_read_playlist, {
                                       <Panel class="tp__full-width" value={ViewType::MetadataQueue.intern()} active={view_page.clone()}>
                                         <ErrorBoundary name={translate.t("LABEL.METADATA_QUEUE")}>
                                           { html_if!(view_page == ViewType::MetadataQueue.intern(), {
                                             <MetadataQueueView/>
                                           })}
                                         </ErrorBoundary>
                                       </Panel>
                                       })}
                                       { html_if!(can_read_epg, {
                                       <Panel class="tp__full-width" value={ViewType::PlaylistEpg.intern()} active={view_page.clone()}>
                                         <ErrorBoundary name={translate.t("LABEL.PLAYLIST_EPG")}>
                                           <EpgView/>
                                         </ErrorBoundary>
                                       </Panel>
                                       })}
                                       { html_if!(is_admin, {
                                           <Panel class="tp__full-width" value={ViewType::Rbac.intern()} active={view_page.clone()}>
                                               <ErrorBoundary name={translate.t("LABEL.RBAC")}>
                                                 <RbacView />
                                               </ErrorBoundary>
                                           </Panel>
                                       })}
                                        { html_if!(can_read_recordings && show_recording, {
                                            <Panel class="tp__full-width" value={ViewType::RecordingLibrary.intern()} active={view_page.clone()}>
                                                <ErrorBoundary name={translate.t("LABEL.RECORDING_LIBRARY")}>
                                                  <RecordingLibraryView active={view_page == ViewType::RecordingLibrary.intern()} />
                                                </ErrorBoundary>
                                            </Panel>
                                        })}
                                        { html_if!(can_read_recordings && show_recording, {
                                            <Panel class="tp__full-width" value={ViewType::RecordingRules.intern()} active={view_page.clone()}>
                                                <ErrorBoundary name={translate.t("LABEL.RECORDING_RULES")}>
                                                  <RecordingRulesView active={view_page == ViewType::RecordingRules.intern()} />
                                                </ErrorBoundary>
                                            </Panel>
                                        })}
                                    </>
                                }
                            }
                       }
                    </div>
              </div>
            </div>
        </DialogProvider>
        </ContextProvider<FailoverGroupsNavigation>>
        </PluginUiProvider>
        </ContextProvider<PlaylistContext>>
        </ContextProvider<StatusContext>>
        </ContextProvider<ConfigContext>>
    }
}

#[cfg(test)]
mod tests {
    use super::{is_allowed_home_view, resolve_home_view, resolve_visible_home_view};
    use crate::model::ViewType;

    fn full_access() -> super::HomeViewAccess {
        super::HomeViewAccess {
            setup_mode: false,
            show_streams_page: true,
            show_stream_history: true,
            show_recording: true,
            can_read_system_status: true,
            can_read_config: true,
            can_read_users: true,
            can_write_users: true,
            can_read_sources: true,
            can_write_playlist: true,
            can_read_playlist: true,
            can_read_epg: true,
            can_read_recordings: true,
            can_read_job_lanes: true,
            is_admin: true,
            can_watch_as_user: true,
        }
    }

    #[test]
    fn resolve_home_view_falls_back_for_unknown_hash() {
        let resolved = resolve_home_view(None, ViewType::Dashboard, full_access());

        assert_eq!(resolved, ViewType::Dashboard);
    }

    #[test]
    fn resolve_visible_home_view_waits_for_configured_landing_page_without_hash() {
        let resolved = resolve_visible_home_view(None, None, None, full_access());

        assert_eq!(resolved, None);
    }

    #[test]
    fn resolve_visible_home_view_uses_configured_landing_page_when_hash_missing() {
        let resolved = resolve_visible_home_view(None, Some(Some(ViewType::Streams)), None, full_access());

        assert_eq!(resolved, Some(ViewType::Streams));
    }

    #[test]
    fn resolve_visible_home_view_uses_last_page_when_landing_page_is_none() {
        let resolved = resolve_visible_home_view(None, Some(None), Some(ViewType::Streams), full_access());

        assert_eq!(resolved, Some(ViewType::Streams));
    }

    #[test]
    fn resolve_home_view_rejects_disallowed_hash() {
        let resolved = resolve_home_view(
            Some(ViewType::Users),
            ViewType::Dashboard,
            super::HomeViewAccess {
                can_read_users: false,
                can_write_users: false,
                can_read_config: false,
                can_read_sources: false,
                can_write_playlist: false,
                can_read_playlist: false,
                can_read_epg: false,
                can_read_system_status: false,
                is_admin: false,
                can_watch_as_user: false,
                ..full_access()
            },
        );

        assert_eq!(resolved, ViewType::Dashboard);
    }

    #[test]
    fn resolve_home_view_maps_hidden_streams_page_to_stats() {
        let resolved = resolve_home_view(
            Some(ViewType::Streams),
            ViewType::Dashboard,
            super::HomeViewAccess {
                show_streams_page: false,
                can_read_users: false,
                can_write_users: false,
                can_read_config: false,
                can_read_sources: false,
                can_write_playlist: false,
                can_read_playlist: false,
                can_read_epg: false,
                is_admin: false,
                can_watch_as_user: false,
                ..full_access()
            },
        );

        assert_eq!(resolved, ViewType::Stats);
    }

    #[test]
    fn is_allowed_home_view_allows_only_config_in_setup_mode() {
        let access = super::HomeViewAccess { setup_mode: true, ..full_access() };
        assert!(is_allowed_home_view(ViewType::Config, access));
        assert!(!is_allowed_home_view(ViewType::Dashboard, access));
    }

    #[test]
    fn is_allowed_home_view_logs_requires_system_read() {
        let mut access = full_access();
        assert!(is_allowed_home_view(ViewType::Logs, access));

        access.can_read_system_status = false;
        assert!(!is_allowed_home_view(ViewType::Logs, access));
    }

    #[test]
    fn is_allowed_home_view_stream_history_checks_permission_and_config() {
        let mut access = full_access();
        assert!(is_allowed_home_view(ViewType::StreamHistory, access));

        access.show_stream_history = false;
        assert!(!is_allowed_home_view(ViewType::StreamHistory, access));

        access.show_stream_history = true;
        access.can_read_system_status = false;
        assert!(!is_allowed_home_view(ViewType::StreamHistory, access));
    }

    #[test]
    fn resolve_home_view_rejects_stream_history_when_disabled() {
        let access = super::HomeViewAccess { show_stream_history: false, ..full_access() };
        let resolved = resolve_home_view(Some(ViewType::StreamHistory), ViewType::Dashboard, access);
        assert_eq!(resolved, ViewType::Dashboard);
    }

    #[test]
    fn is_allowed_home_view_recording_checks_permission_and_config() {
        let mut access = full_access();
        assert!(is_allowed_home_view(ViewType::RecordingLibrary, access));
        assert!(is_allowed_home_view(ViewType::RecordingRules, access));
        assert!(is_allowed_home_view(ViewType::RecordingRuleForm, access));

        access.show_recording = false;
        assert!(!is_allowed_home_view(ViewType::RecordingLibrary, access));
        assert!(!is_allowed_home_view(ViewType::RecordingRules, access));
        assert!(!is_allowed_home_view(ViewType::RecordingRuleForm, access));

        access.show_recording = true;
        access.can_read_recordings = false;
        assert!(!is_allowed_home_view(ViewType::RecordingLibrary, access));
        assert!(!is_allowed_home_view(ViewType::RecordingRules, access));
        assert!(!is_allowed_home_view(ViewType::RecordingRuleForm, access));
    }

    #[test]
    fn resolve_home_view_rejects_recording_when_disabled() {
        let access = super::HomeViewAccess { show_recording: false, ..full_access() };
        assert_eq!(
            resolve_home_view(Some(ViewType::RecordingLibrary), ViewType::Dashboard, access),
            ViewType::Dashboard
        );
        assert_eq!(resolve_home_view(Some(ViewType::RecordingRules), ViewType::Dashboard, access), ViewType::Dashboard);
        assert_eq!(
            resolve_home_view(Some(ViewType::RecordingRuleForm), ViewType::Dashboard, access),
            ViewType::Dashboard
        );
    }

    #[test]
    fn is_allowed_home_view_playlist_stats_requires_playlist_read() {
        let mut access = full_access();
        assert!(is_allowed_home_view(ViewType::PlaylistStats, access));

        access.can_read_playlist = false;
        assert!(!is_allowed_home_view(ViewType::PlaylistStats, access));
    }

    #[test]
    fn is_allowed_home_view_tv_channels_requires_system_read() {
        let mut access = full_access();
        const { assert!(crate::app::components::sidebar::TV_CHANNELS_ENABLED) }
        assert!(is_allowed_home_view(ViewType::TvChannels, access));

        access.can_read_system_status = false;
        assert!(!is_allowed_home_view(ViewType::TvChannels, access));
    }
}
