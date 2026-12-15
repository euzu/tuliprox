use crate::{
    app::components::{
        api_user::playlist::ApiUserPlaylist,
        loading_indicator::BusyIndicator,
        music::player::{MusicPlayerBar, MusicPlayerProvider},
        theme::Theme,
        AppIcon, ErrorBoundary, IconButton, LanguagePicker, MusicTabPlaceholder, TabItem, TabSet, ThemePicker,
        ToastrView, WebsocketStatus,
    },
    hooks::use_service_context,
    i18n::use_translation,
    provider::DialogProvider,
};
use std::rc::Rc;
use yew::{component, html, platform::spawn_local, use_effect_with, use_state, Callback, Html};

const TAB_PLAYLIST: &str = "playlist";
const TAB_MUSIC: &str = "music";

#[component]
pub fn ApiUserView() -> Html {
    let services = use_service_context();
    let translate = use_translation();
    let theme = use_state(Theme::get_current_theme);
    let music_available = use_state(|| false);

    {
        let music_available = music_available.clone();
        let music = Rc::clone(&services.music);
        use_effect_with((), move |()| {
            spawn_local(async move {
                if let Ok(Some(capabilities)) = music.get_capabilities().await {
                    music_available.set(capabilities.music);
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

    let playlist_body = html! {
        <ErrorBoundary name={translate.t("LABEL.PLAYLIST")}>
            <ApiUserPlaylist />
        </ErrorBoundary>
    };

    let body = if *music_available {
        let tabs = Rc::new(vec![
            TabItem {
                id: TAB_PLAYLIST.to_string(),
                title: translate.t("LABEL.PLAYLIST"),
                icon: "Playlist".to_string(),
                children: playlist_body,
                active_class: None,
                inactive_class: None,
                badge: None,
            },
            TabItem {
                id: TAB_MUSIC.to_string(),
                title: translate.t("LABEL.MUSIC"),
                icon: "Music".to_string(),
                children: html! {
                    <ErrorBoundary name={translate.t("LABEL.MUSIC")}>
                        <MusicTabPlaceholder />
                    </ErrorBoundary>
                },
                active_class: None,
                inactive_class: None,
                badge: None,
            },
        ]);
        html! {
            <MusicPlayerProvider>
                <TabSet tabs={tabs} />
                <MusicPlayerBar />
            </MusicPlayerProvider>
        }
    } else {
        playlist_body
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
    use super::{TAB_MUSIC, TAB_PLAYLIST};

    #[test]
    fn music_tab_ids_stay_stable_for_the_tab_switch() {
        assert_eq!(TAB_PLAYLIST, "playlist");
        assert_eq!(TAB_MUSIC, "music");
        assert_ne!(TAB_PLAYLIST, TAB_MUSIC);
    }
}
