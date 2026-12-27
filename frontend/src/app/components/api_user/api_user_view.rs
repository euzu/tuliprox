use crate::{
    app::components::{
        api_user::playlist::ApiUserPlaylist,
        loading_indicator::BusyIndicator,
        music::player::{MusicPlayerBar, MusicPlayerProvider},
        theme::Theme,
        web_player::{
            TitleKind, WebFavourites, WebPlayerHome, WebPlayerLive, WebPlayerRecordings, WebPlayerSports,
            WebPlayerTitles, WebProgressGate,
        },
        AppIcon, ErrorBoundary, IconButton, LanguagePicker, MusicTab, TabItem, TabSet, TextButton, ThemePicker,
        ToastrView, WebsocketStatus,
    },
    hooks::use_service_context,
    i18n::use_translation,
    provider::DialogProvider,
    services::{
        is_playing_as_user, season_available, sports_available, standings_available, stop_playing_as_user,
        RecordingService,
    },
};
use std::rc::Rc;
use yew::{
    component, html, platform::spawn_local, use_callback, use_effect_with, use_memo, use_mut_ref, use_state, Callback,
    ContextProvider, Html,
};

const TAB_PLAYLIST: &str = "playlist";
const TAB_HOME: &str = "home";
const TAB_LIVE: &str = "live";
const TAB_SPORTS: &str = "sports";
const TAB_MOVIES: &str = "movies";
const TAB_SERIES: &str = "series";
const TAB_RECORDINGS: &str = "recordings";
const TAB_MUSIC: &str = "music";

fn tab(id: &str, title: String, icon: &str, content: Html) -> TabItem {
    TabItem {
        id: id.to_string(),
        title: title.clone(),
        icon: icon.to_string(),
        children: html! { <ErrorBoundary name={title}>{ content }</ErrorBoundary> },
        active_class: None,
        inactive_class: None,
        badge: None,
    }
}

#[component]
pub fn ApiUserView() -> Html {
    let services = use_service_context();
    let translate = use_translation();
    let theme = use_state(Theme::get_current_theme);
    let music_available = use_state(|| false);
    let player_available = use_state(|| false);
    let sports_tab_available = use_state(|| false);
    let sports_standings_available = use_state(|| false);
    let sports_season_available = use_state(|| false);
    let recordings_available = use_state(|| false);
    let active_tab = use_state(|| TAB_PLAYLIST.to_string());
    // The player opens first, unless the user already went somewhere.
    let tab_chosen = use_mut_ref(|| false);
    let home_open_movie = use_state(|| None::<u32>);
    let home_open_series = use_state(|| None::<u32>);
    let playing_as_user = is_playing_as_user();
    let progress_gate = use_memo((), |()| WebProgressGate::default());

    {
        let (
            music_available,
            player_available,
            recordings_available,
            active_tab,
            sports_tab_available,
            sports_standings_available,
            sports_season_available,
        ) = (
            music_available.clone(),
            player_available.clone(),
            recordings_available.clone(),
            active_tab.setter(),
            sports_tab_available.setter(),
            sports_standings_available.setter(),
            sports_season_available.setter(),
        );
        let music = Rc::clone(&services.music);
        let tab_chosen = Rc::clone(&tab_chosen);
        use_effect_with((), move |()| {
            spawn_local(async move {
                if let Ok(Some(capabilities)) = music.get_capabilities().await {
                    music_available.set(capabilities.music);
                    if capabilities.web_player {
                        if !*tab_chosen.borrow() {
                            active_tab.set(TAB_HOME.to_string());
                        }
                        player_available.set(true);
                        sports_tab_available.set(sports_available(&capabilities));
                        sports_standings_available.set(standings_available(&capabilities));
                        sports_season_available.set(season_available(&capabilities));
                    }
                    // The recordings tab needs the read permission and a
                    // running DVR, checked like the admin preflight does.
                    let may_read = capabilities.recording_enabled
                        && capabilities.effective_permissions.iter().any(|name| name == "recording.read");
                    if may_read && RecordingService::new().ensure_available().await.is_ok() {
                        recordings_available.set(true);
                    }
                }
            });
        });
    }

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

    // A home card opens its title on the movies or series tab through the active tab.
    let open_movie = {
        let (set_movie, set_series, set_tab) =
            (home_open_movie.setter(), home_open_series.setter(), active_tab.setter());
        use_callback((), move |virtual_id: u32, ()| {
            set_series.set(None);
            set_movie.set(Some(virtual_id));
            set_tab.set(TAB_MOVIES.to_string());
        })
    };
    let open_series = {
        let (set_movie, set_series, set_tab) =
            (home_open_movie.setter(), home_open_series.setter(), active_tab.setter());
        use_callback((), move |virtual_id: u32, ()| {
            set_movie.set(None);
            set_series.set(Some(virtual_id));
            set_tab.set(TAB_SERIES.to_string());
        })
    };

    let mut tabs = Vec::new();
    if *player_available {
        // Hidden tabs stay mounted; leaving one of these has to end the stream.
        let while_open = |id: &str, page: Html| if *active_tab == id { page } else { Html::default() };
        let home = while_open(
            TAB_HOME,
            html! {
                <WebPlayerHome
                    on_open_movie={open_movie.clone()}
                    on_open_series={open_series.clone()}
                    sports_available={*sports_tab_available}
                />
            },
        );
        let live = while_open(TAB_LIVE, html! { <WebPlayerLive /> });
        let sports = while_open(
            TAB_SPORTS,
            html! {
                <WebPlayerSports
                    standings_available={*sports_standings_available}
                    season_available={*sports_season_available}
                />
            },
        );
        let movies = while_open(
            TAB_MOVIES,
            html! { <WebPlayerTitles kind={TitleKind::Movies} open_virtual_id={*home_open_movie} /> },
        );
        let series = while_open(
            TAB_SERIES,
            html! { <WebPlayerTitles kind={TitleKind::Series} open_virtual_id={*home_open_series} /> },
        );
        tabs.push(tab(TAB_HOME, translate.t("LABEL.WEB_PLAYER_HOME"), "Gallery", home));
        tabs.push(tab(TAB_LIVE, translate.t("LABEL.LIVE_TV"), "Live", live));
        if *sports_tab_available {
            tabs.push(tab(TAB_SPORTS, translate.t("LABEL.WEB_PLAYER_SPORTS"), "Throphy", sports));
        }
        tabs.push(tab(TAB_MOVIES, translate.t("LABEL.WEB_PLAYER_MOVIES"), "Movie", movies));
        tabs.push(tab(TAB_SERIES, translate.t("LABEL.SERIES"), "Series", series));
        if *recordings_available {
            let recordings = while_open(TAB_RECORDINGS, html! { <WebPlayerRecordings /> });
            tabs.push(tab(TAB_RECORDINGS, translate.t("LABEL.WEB_PLAYER_RECORDINGS"), "Record", recordings));
        }
    }
    // The lists belong to the user, an administrator only plays.
    if !playing_as_user {
        tabs.push(tab(TAB_PLAYLIST, translate.t("LABEL.PLAYLIST"), "Playlist", html! { <ApiUserPlaylist /> }));
    }
    if *music_available {
        tabs.push(tab(TAB_MUSIC, translate.t("LABEL.MUSIC"), "Music", html! { <MusicTab /> }));
    }

    let on_tab_change = {
        let (set_tab, set_movie, set_series) =
            (active_tab.setter(), home_open_movie.setter(), home_open_series.setter());
        Callback::from(move |id| {
            *tab_chosen.borrow_mut() = true;
            set_movie.set(None);
            set_series.set(None);
            set_tab.set(id);
        })
    };
    let body = if tabs.len() == 1 {
        tabs.swap_remove(0).children
    } else {
        html! { <TabSet tabs={Rc::new(tabs)} active_tab={Some((*active_tab).clone())} {on_tab_change} /> }
    };
    let body = if *player_available {
        html! {
            <ContextProvider<WebProgressGate> context={(*progress_gate).clone()}>
                <WebFavourites>
                    { body }
                </WebFavourites>
            </ContextProvider<WebProgressGate>>
        }
    } else {
        body
    };
    let body = if *music_available {
        html! {
            <MusicPlayerProvider>
                { body }
                <MusicPlayerBar />
            </MusicPlayerProvider>
        }
    } else {
        body
    };

    html! {
        <DialogProvider>
            <ToastrView />
            <div class="tp__app">
               <BusyIndicator />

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
                            if playing_as_user {
                                <span class="tp__web-player-as">{ services.auth.get_username() }</span>
                                <TextButton name="leave_web_player" icon="Back"
                                    title={translate.t("LABEL.ADMINISTRATION")}
                                    onclick={Callback::from(|_: String| stop_playing_as_user())} />
                            }
                            <WebsocketStatus/>
                            <LanguagePicker />
                            <ThemePicker theme={*theme} on_select={handle_theme_select} />
                            if !playing_as_user {
                                <IconButton name="Logout" icon="Logout" onclick={handle_logout} />
                            }
                        </div>
                    </div>
                    <div class="tp__app-main__body">
                        { body }
                    </div>
              </div>
            </div>
        </DialogProvider>
    }
}

#[cfg(test)]
mod tests {
    use super::{TAB_HOME, TAB_LIVE, TAB_MOVIES, TAB_MUSIC, TAB_PLAYLIST, TAB_RECORDINGS, TAB_SERIES, TAB_SPORTS};

    #[test]
    fn tab_ids_stay_stable_for_the_tab_switch() {
        assert_eq!(TAB_PLAYLIST, "playlist");
        assert_eq!(TAB_MUSIC, "music");
        assert_eq!(TAB_HOME, "home");
        assert_eq!(TAB_LIVE, "live");
        assert_eq!(TAB_MOVIES, "movies");
        assert_eq!(TAB_SERIES, "series");
        assert_eq!(TAB_RECORDINGS, "recordings");
        assert_eq!(TAB_SPORTS, "sports");
    }
}
