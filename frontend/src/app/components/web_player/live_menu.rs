//! One menu for the buttons the narrow live bar has no room for.

use super::{
    media::VideoTracksPayload,
    sources::{show_source_menu, source_items},
    tracks::{audio_items, show_audio_menu, show_subtitle_menu, subtitle_items, OFF_ITEM},
};
use crate::{
    app::components::{menu_item::MenuItem, popup_menu::PopupMenu, TextButton},
    i18n::use_translation,
};
use shared::model::UserFailoverMemberDto;
use std::rc::Rc;
use wasm_bindgen::JsCast;
use web_sys::{Element, HtmlElement, MouseEvent};
use yew::prelude::*;

/// Menu item name of the back entry of a sub page.
const BACK_ITEM: &str = "back";
/// Menu item name of the programme guide entry.
const GUIDE_ITEM: &str = "guide";
/// Menu item name of the entry that opens the sources page.
const SOURCES_ITEM: &str = "sources";
/// Menu item name of the entry that opens the audio page.
const AUDIO_ITEM: &str = "audio";
/// Menu item name of the entry that opens the subtitles page.
const SUBTITLES_ITEM: &str = "subtitles";
/// Menu item name of the picture-in-picture entry.
const PICTURE_ITEM: &str = "picture";
/// Menu item name of the keyboard shortcuts entry.
const HELP_ITEM: &str = "help";

/// The page of the live menu. The sub pages show in the same open menu, so the
/// menu never opens a popup from a popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum LiveMenuPage {
    /// The entries that lead to the sub pages, plus the direct actions.
    #[default]
    Main,
    /// The sources of the channel.
    Sources,
    /// The sound tracks.
    Audio,
    /// The subtitle tracks.
    Subtitles,
}

impl LiveMenuPage {
    /// The page after a navigation entry was picked: back to the start page, or
    /// to the sub page of the entry. Any other entry changes nothing.
    fn navigate(self, name: &str) -> Self {
        match name {
            BACK_ITEM => Self::Main,
            SOURCES_ITEM => Self::Sources,
            AUDIO_ITEM => Self::Audio,
            SUBTITLES_ITEM => Self::Subtitles,
            _ => self,
        }
    }

    /// This page, unless the list behind it is gone, then the start page.
    fn resolve(self, has_sources: bool, has_audio: bool, has_subtitles: bool) -> Self {
        match self {
            Self::Sources if !has_sources => Self::Main,
            Self::Audio if !has_audio => Self::Main,
            Self::Subtitles if !has_subtitles => Self::Main,
            page => page,
        }
    }
}

/// Picks a choice, acts on it and closes the menu.
fn picked_then_close(action: Callback<String>, on_close: Callback<()>) -> Callback<(String, MouseEvent)> {
    Callback::from(move |(name, _event): (String, MouseEvent)| {
        action.emit(name);
        on_close.emit(());
    })
}

/// Focuses the first entry of the open menu. A page change takes the clicked
/// entry out of the DOM, which would otherwise leave the focus on the body.
fn focus_first_menu_item() {
    let Some(document) = web_sys::window().and_then(|window| window.document()) else {
        return;
    };
    let Ok(Some(first)) = document.query_selector(".tp__popup-menu:not(.hidden) button:not([disabled])") else {
        return;
    };
    if let Ok(button) = first.dyn_into::<HtmlElement>() {
        let _ = button.focus();
    }
}

/// What the live menu shows and answers.
#[derive(Properties, Clone, PartialEq)]
pub(super) struct WebPlayerLiveMenuProps {
    /// The sources of the channel.
    pub(super) sources: Vec<UserFailoverMemberDto>,
    /// Asked to play the source with this virtual id.
    pub(super) on_source: Callback<u32>,
    /// The sound and subtitle tracks of the title that plays.
    pub(super) tracks: Rc<VideoTracksPayload>,
    /// Asked to play the sound track with this id.
    pub(super) on_choose_audio: Callback<String>,
    /// Asked to play the subtitle track with this id, or to switch subtitles off with `None`.
    pub(super) on_choose_subtitle: Callback<Option<String>>,
    /// The active language, for the names of track languages.
    pub(super) locale: String,
    /// Whether the programme guide panel is open, for the check mark on its entry.
    pub(super) guide_open: bool,
    /// Whether the programme guide entry is there at all.
    pub(super) show_guide: bool,
    /// Whether the picture-in-picture entry is there at all.
    pub(super) show_picture: bool,
    /// Asked to turn the programme guide panel on or off.
    pub(super) on_toggle_guide: Callback<String>,
    /// Asked to turn picture in picture on or off.
    pub(super) on_picture: Callback<String>,
    /// Asked to show the keyboard shortcuts.
    pub(super) on_help: Callback<String>,
}

/// One button with a menu for the buttons of the live bar that have no room in
/// the narrow bar. The bar shows it only there; on a wide picture it stays hidden.
#[component]
pub(super) fn WebPlayerLiveMenu(props: &WebPlayerLiveMenuProps) -> Html {
    let translate = use_translation();
    let open = use_state(|| false);
    let page = use_state(LiveMenuPage::default);
    let anchor = use_node_ref();
    let button = use_node_ref();

    let has_sources = show_source_menu(&props.sources);
    let has_audio = show_audio_menu(&props.tracks.audio);
    let has_subtitles = show_subtitle_menu(&props.tracks.subtitles);
    let shown_page = page.resolve(has_sources, has_audio, has_subtitles);

    {
        // Keep the state on the page that is shown, so a list that comes back
        // does not reopen its page on its own.
        let page = page.clone();
        use_effect_with((shown_page, *page), move |(shown, current)| {
            if shown != current {
                page.set(*shown);
            }
            || ()
        });
    }
    {
        // A page change replaces the entries, the clicked one included, so the
        // focus lands on the first entry of the new page.
        let is_open = *open;
        use_effect_with((shown_page, is_open), move |(_, is_open)| {
            if *is_open {
                focus_first_menu_item();
            }
            || ()
        });
    }

    let on_open = {
        let (open, page) = (open.clone(), page.clone());
        use_callback((), move |_: String, ()| {
            page.set(LiveMenuPage::Main);
            open.set(true);
        })
    };
    let on_close = {
        let (open, page, button) = (open.clone(), page.clone(), button.clone());
        use_callback((), move |(), ()| {
            page.set(LiveMenuPage::Main);
            open.set(false);
            if let Some(button) = button.cast::<HtmlElement>() {
                let _ = button.focus();
            }
        })
    };
    let on_navigate = {
        let page = page.clone();
        use_callback(*page, move |(name, _event): (String, MouseEvent), current: &LiveMenuPage| {
            page.set(current.navigate(&name));
        })
    };
    let on_source_picked = {
        let on_close = on_close.clone();
        use_callback(props.on_source.clone(), move |(name, _event): (String, MouseEvent), on_source| {
            if let Ok(member_vid) = name.parse() {
                on_source.emit(member_vid);
            }
            on_close.emit(());
        })
    };
    let on_audio_picked = {
        let on_close = on_close.clone();
        use_callback(props.on_choose_audio.clone(), move |(name, _event): (String, MouseEvent), emit| {
            emit.emit(name);
            on_close.emit(());
        })
    };
    let on_subtitle_picked = {
        let on_close = on_close.clone();
        use_callback(props.on_choose_subtitle.clone(), move |(name, _event): (String, MouseEvent), emit| {
            emit.emit(if name == OFF_ITEM { None } else { Some(name) });
            on_close.emit(());
        })
    };
    let on_guide_picked = picked_then_close(props.on_toggle_guide.clone(), on_close.clone());
    let on_picture_picked = picked_then_close(props.on_picture.clone(), on_close.clone());
    let on_help_picked = picked_then_close(props.on_help.clone(), on_close.clone());

    let back_item = html! {
        <MenuItem
            name={BACK_ITEM}
            label={translate.t("LABEL.BACK")}
            class="tp__web-player-tracks__item"
            onclick={on_navigate.clone()}
        />
    };
    let main_items = html! {
        <>
            if props.show_guide {
                <MenuItem
                    name={GUIDE_ITEM}
                    label={translate.t("LABEL.WEB_PLAYER_PROGRAMME_GUIDE")}
                    icon={if props.guide_open { "CheckMark" } else { "Epg" }}
                    class={if props.guide_open { "tp__web-player-tracks__item active" } else { "tp__web-player-tracks__item" }}
                    onclick={on_guide_picked.clone()}
                />
            }
            if has_sources {
                <MenuItem
                    name={SOURCES_ITEM}
                    label={translate.t("LABEL.SWITCH_SOURCE")}
                    icon="Failover"
                    class="tp__web-player-tracks__item"
                    onclick={on_navigate.clone()}
                />
            }
            if has_audio {
                <MenuItem
                    name={AUDIO_ITEM}
                    label={translate.t("LABEL.WEB_PLAYER_AUDIO_TRACK")}
                    icon="Volume"
                    class="tp__web-player-tracks__item"
                    onclick={on_navigate.clone()}
                />
            }
            if has_subtitles {
                <MenuItem
                    name={SUBTITLES_ITEM}
                    label={translate.t("LABEL.WEB_PLAYER_SUBTITLES")}
                    icon="Language"
                    class="tp__web-player-tracks__item"
                    onclick={on_navigate.clone()}
                />
            }
            if props.show_picture {
                <MenuItem
                    name={PICTURE_ITEM}
                    label={translate.t("LABEL.WEB_PLAYER_PICTURE_IN_PICTURE")}
                    icon="Video"
                    class="tp__web-player-tracks__item"
                    onclick={on_picture_picked.clone()}
                />
            }
            <MenuItem
                name={HELP_ITEM}
                label={translate.t("LABEL.WEB_PLAYER_SHORTCUTS")}
                icon="Help"
                class="tp__web-player-tracks__item"
                onclick={on_help_picked.clone()}
            />
        </>
    };
    let items = match shown_page {
        LiveMenuPage::Main => main_items,
        LiveMenuPage::Sources => html! {
            <>
                { back_item }
                { source_items(&props.sources, &on_source_picked) }
            </>
        },
        LiveMenuPage::Audio => html! {
            <>
                { back_item }
                { audio_items(&translate, &props.locale, &props.tracks.audio, &on_audio_picked) }
            </>
        },
        LiveMenuPage::Subtitles => html! {
            <>
                { back_item }
                { subtitle_items(&translate, &props.locale, &props.tracks.subtitles, &on_subtitle_picked) }
            </>
        },
    };

    html! {
        <>
            <span class="tp__web-player-stage__live-menu" ref={anchor.clone()}>
                <TextButton
                    button_ref={Some(button)}
                    name="live-menu"
                    icon="Popup"
                    title={translate.t("LABEL.WEB_PLAYER_MORE")}
                    hint={translate.t("LABEL.WEB_PLAYER_MORE")}
                    aria_haspopup="menu"
                    onclick={on_open}
                />
            </span>
            <PopupMenu is_open={*open} anchor_ref={anchor.cast::<Element>()} {on_close}>
                { items }
            </PopupMenu>
        </>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_goes_to_the_sub_pages_and_back() {
        assert_eq!(LiveMenuPage::Main.navigate(SOURCES_ITEM), LiveMenuPage::Sources);
        assert_eq!(LiveMenuPage::Main.navigate(AUDIO_ITEM), LiveMenuPage::Audio);
        assert_eq!(LiveMenuPage::Main.navigate(SUBTITLES_ITEM), LiveMenuPage::Subtitles);
        assert_eq!(LiveMenuPage::Sources.navigate(BACK_ITEM), LiveMenuPage::Main);
        assert_eq!(LiveMenuPage::Audio.navigate(BACK_ITEM), LiveMenuPage::Main);
        assert_eq!(LiveMenuPage::Subtitles.navigate(BACK_ITEM), LiveMenuPage::Main);
        assert_eq!(LiveMenuPage::Main.navigate(BACK_ITEM), LiveMenuPage::Main);
    }

    #[test]
    fn navigation_keeps_the_page_on_any_other_entry() {
        assert_eq!(LiveMenuPage::Audio.navigate(GUIDE_ITEM), LiveMenuPage::Audio);
        assert_eq!(LiveMenuPage::Sources.navigate(""), LiveMenuPage::Sources);
        assert_eq!(LiveMenuPage::Main.navigate("unknown"), LiveMenuPage::Main);
    }

    #[test]
    fn a_page_without_its_list_falls_back_to_the_start_page() {
        assert_eq!(LiveMenuPage::Sources.resolve(false, true, true), LiveMenuPage::Main);
        assert_eq!(LiveMenuPage::Audio.resolve(true, false, true), LiveMenuPage::Main);
        assert_eq!(LiveMenuPage::Subtitles.resolve(true, true, false), LiveMenuPage::Main);
        assert_eq!(LiveMenuPage::Sources.resolve(true, false, false), LiveMenuPage::Sources);
        assert_eq!(LiveMenuPage::Audio.resolve(false, true, false), LiveMenuPage::Audio);
        assert_eq!(LiveMenuPage::Subtitles.resolve(false, false, true), LiveMenuPage::Subtitles);
        assert_eq!(LiveMenuPage::Main.resolve(false, false, false), LiveMenuPage::Main);
    }
}
