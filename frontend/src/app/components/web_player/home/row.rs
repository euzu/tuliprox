use super::{
    super::titles::{row_move_index, GridNavKey},
    card::HomeCard,
    model::{HomeAction, HomeCardEntry, HomeRowKind, RowStatus},
};
use crate::{
    app::components::{LoadingIndicator, TextButton},
    i18n::use_translation,
};
use std::rc::Rc;
use wasm_bindgen::JsCast;
use web_sys::{Element, HtmlElement};
use yew::prelude::*;

#[derive(Properties, Clone)]
pub struct HomeRowProps {
    pub heading: String,
    pub status: RowStatus,
    pub items: Rc<Vec<Rc<HomeCardEntry>>>,
    pub is_rtl: bool,
    /// The row to load again after a failure.
    #[prop_or_default]
    pub retry: Option<HomeRowKind>,
    #[prop_or_default]
    pub on_retry: Callback<HomeRowKind>,
    pub on_activate: Callback<HomeAction>,
}

impl PartialEq for HomeRowProps {
    fn eq(&self, other: &Self) -> bool {
        self.heading == other.heading
            && self.status == other.status
            && Rc::ptr_eq(&self.items, &other.items)
            && self.is_rtl == other.is_rtl
            && self.retry == other.retry
            && self.on_retry == other.on_retry
            && self.on_activate == other.on_activate
    }
}

/// One sideways shelf. Loading, failed and empty rows have their own small rendering.
#[component]
pub fn HomeRow(props: &HomeRowProps) -> Html {
    let translate = use_translation();
    let track_ref = use_node_ref();
    let on_keydown = {
        let track_ref = track_ref.clone();
        let count = props.items.len();
        let is_rtl = props.is_rtl;
        use_callback((count, is_rtl), move |(index, event): (usize, KeyboardEvent), (count, is_rtl)| {
            let Some(nav_key) = GridNavKey::from_key(&event.key()) else {
                return;
            };
            let Some(next_idx) = row_move_index(index, *count, nav_key, *is_rtl) else {
                return;
            };
            let Some(track) = track_ref.cast::<Element>() else {
                return;
            };
            event.prevent_default();
            if let Some(next_card) = u32::try_from(next_idx)
                .ok()
                .and_then(|idx| track.children().item(idx))
                .and_then(|el| el.dyn_into::<HtmlElement>().ok())
            {
                let _ = next_card.focus();
            }
        })
    };
    let on_retry_btn = {
        let (retry, on_retry) = (props.retry, props.on_retry.clone());
        Callback::from(move |_: String| retry.into_iter().for_each(|kind| on_retry.emit(kind)))
    };

    match props.status {
        RowStatus::Hidden | RowStatus::Loaded(0) => Html::default(),
        RowStatus::Loading => html! {
            <section class="tp__web-player-home__row">
                <h2 class="tp__web-player-home__row-title">{ &props.heading }</h2>
                <div class="tp__web-player-home__row-loading">
                    <LoadingIndicator loading={true} />
                </div>
            </section>
        },
        RowStatus::Failed => html! {
            <section class="tp__web-player-home__row">
                <h2 class="tp__web-player-home__row-title">{ &props.heading }</h2>
                <div class="tp__web-player-home__row-error">
                    <span class="tp__error-text">{ translate.t("LABEL.WEB_PLAYER_LOAD_FAILED") }</span>
                    <TextButton name="retry-row" icon="Refresh" title={translate.t("LABEL.RETRY")} onclick={on_retry_btn} />
                </div>
            </section>
        },
        RowStatus::Loaded(_) => html! {
            <section class="tp__web-player-home__row">
                <h2 class="tp__web-player-home__row-title">{ &props.heading }</h2>
                <div class="tp__web-player-home__track" ref={track_ref} role="region" aria-label={props.heading.clone()}>
                    { for props.items.iter().enumerate().map(|(index, entry)| html! {
                        <HomeCard
                            key={index}
                            entry={Rc::clone(entry)}
                            {index}
                            on_activate={props.on_activate.clone()}
                            on_keydown={on_keydown.clone()}
                        />
                    }) }
                </div>
            </section>
        },
    }
}
