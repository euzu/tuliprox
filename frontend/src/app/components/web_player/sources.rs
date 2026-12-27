//! Choice between the sources of a failover group.

use crate::{
    app::components::{menu_item::MenuItem, popup_menu::PopupMenu, TextButton},
    i18n::use_translation,
};
use shared::model::UserFailoverMemberDto;
use web_sys::{Element, HtmlElement, MouseEvent};
use yew::prelude::*;

#[derive(Properties, Clone, PartialEq)]
pub(super) struct WebPlayerSourcesProps {
    pub(super) sources: Vec<UserFailoverMemberDto>,
    /// Asked to play the source with this virtual id.
    pub(super) on_source: Callback<u32>,
}

/// The source items of a menu, with the check mark on the playing source.
pub(super) fn source_items(sources: &[UserFailoverMemberDto], onclick: &Callback<(String, MouseEvent)>) -> Html {
    html! {
        <>
            { for sources.iter().map(|source| html! {
                <MenuItem
                    name={source.member_vid.to_string()}
                    label={source.title.clone()}
                    icon={if source.current { "CheckMark" } else { "" }}
                    class={classes!("tp__web-player-tracks__item", source.current.then_some("active")).to_string()}
                    onclick={onclick.clone()}
                />
            }) }
        </>
    }
}

/// Whether the source button is there: only when there is a choice.
pub(super) const fn show_source_menu(sources: &[UserFailoverMemberDto]) -> bool { sources.len() >= 2 }

/// One button with the sources of the channel, only when there is a choice.
#[component]
pub(super) fn WebPlayerSources(props: &WebPlayerSourcesProps) -> Html {
    let translate = use_translation();
    let open = use_state(|| false);
    let anchor = use_node_ref();
    let button = use_node_ref();

    let on_open = {
        let open = open.clone();
        use_callback((), move |_: String, ()| open.set(true))
    };
    let on_close = {
        let (open, button) = (open.clone(), button.clone());
        use_callback((), move |(), ()| {
            open.set(false);
            if let Some(button) = button.cast::<HtmlElement>() {
                let _ = button.focus();
            }
        })
    };
    let on_picked = {
        let on_close = on_close.clone();
        use_callback(props.on_source.clone(), move |(name, _event): (String, MouseEvent), on_source| {
            if let Ok(member_vid) = name.parse() {
                on_source.emit(member_vid);
            }
            on_close.emit(());
        })
    };
    if !show_source_menu(&props.sources) {
        return Html::default();
    }
    html! {
        <>
            <span class="tp__web-player-tracks__anchor" ref={anchor.clone()}>
                <TextButton
                    button_ref={Some(button)}
                    name="switch-source"
                    icon="Failover"
                    title={translate.t("LABEL.SWITCH_SOURCE")}
                    hint={translate.t("LABEL.SWITCH_SOURCE")}
                    aria_haspopup="menu"
                    onclick={on_open}
                />
            </span>
            <PopupMenu is_open={*open} anchor_ref={anchor.cast::<Element>()} {on_close}>
                { source_items(&props.sources, &on_picked) }
            </PopupMenu>
        </>
    }
}
