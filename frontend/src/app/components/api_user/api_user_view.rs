use crate::{
    app::components::{
        api_user::playlist::ApiUserPlaylist,
        loading_indicator::BusyIndicator,
        music::player::{MusicPlayerBar, MusicPlayerProvider},
        theme::Theme,
        web_player::WebPlayerLive,
        AppIcon, ErrorBoundary, IconButton, LanguagePicker, MusicTab, TabItem, TabSet, ThemePicker, ToastrView,
        WebsocketStatus,
    },
    hooks::use_service_context,
    i18n::use_translation,
    provider::DialogProvider,
};
use std::rc::Rc;
use yew::{component, html, platform::spawn_local, use_effect_with, use_state, Callback, Html};

const TAB_PLAYLIST: &str = "playlist";
const TAB_LIVE: &str = "live";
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
    let active_tab = use_state(|| TAB_PLAYLIST.to_string());

    {
        let (music_available, player_available) = (music_available.clone(), player_available.clone());
        let music = Rc::clone(&services.music);
        use_effect_with((), move |()| {
            spawn_local(async move {
                if let Ok(Some(capabilities)) = music.get_capabilities().await {
                    music_available.set(capabilities.music);
                    player_available.set(capabilities.web_player);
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

    let mut tabs = vec![tab(TAB_PLAYLIST, translate.t("LABEL.PLAYLIST"), "Playlist", html! { <ApiUserPlaylist /> })];
    if *player_available {
        // Hidden tabs stay mounted; leaving this one has to end the stream.
        let live = if *active_tab == TAB_LIVE {
            html! { <WebPlayerLive /> }
        } else {
            Html::default()
        };
        tabs.push(tab(TAB_LIVE, translate.t("LABEL.LIVE_TV"), "Live", live));
    }
    if *music_available {
        tabs.push(tab(TAB_MUSIC, translate.t("LABEL.MUSIC"), "Music", html! { <MusicTab /> }));
    }

    let on_tab_change = {
        let active_tab = active_tab.setter();
        Callback::from(move |id| active_tab.set(id))
    };
    let body = if tabs.len() == 1 {
        tabs.swap_remove(0).children
    } else {
        html! { <TabSet tabs={Rc::new(tabs)} {on_tab_change} /> }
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
                            <WebsocketStatus/>
                            <LanguagePicker />
                            <ThemePicker theme={*theme} on_select={handle_theme_select} />
                            <IconButton name="Logout" icon="Logout" onclick={handle_logout} />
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
    use super::{TAB_LIVE, TAB_MUSIC, TAB_PLAYLIST};

    #[test]
    fn tab_ids_stay_stable_for_the_tab_switch() {
        assert_eq!(TAB_PLAYLIST, "playlist");
        assert_eq!(TAB_MUSIC, "music");
        assert_eq!(TAB_LIVE, "live");
    }
}
