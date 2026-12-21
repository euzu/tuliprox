//! Row and page selection checkboxes for paged tables. Both report back
//! through callbacks and keep no selection state of their own.

use crate::app::components::Checkbox;
use yew::prelude::*;

/// Checkbox props of one table row. `on_toggle` receives the row id.
#[derive(Properties, Clone, PartialEq)]
pub struct SelectionRowCheckboxProps<I: Clone + PartialEq + 'static> {
    pub id: I,
    pub checked: bool,
    #[prop_or_default]
    pub disabled: bool,
    #[prop_or_default]
    pub aria_label: Option<String>,
    pub on_toggle: Callback<I>,
}

/// A row checkbox that reports its row id on every change.
#[component]
pub fn SelectionRowCheckbox<I: Clone + PartialEq + 'static>(props: &SelectionRowCheckboxProps<I>) -> Html {
    let id = props.id.clone();
    let on_toggle = props.on_toggle.clone();
    let onchange = Callback::from(move |_event: Event| on_toggle.emit(id.clone()));
    html! {
        <span class="tp__selection-checkbox" onclick={Callback::from(|e: MouseEvent| e.stop_propagation())}>
            <Checkbox checked={props.checked} disabled={props.disabled} aria_label={props.aria_label.clone()}
                onchange={onchange} />
        </span>
    }
}

/// Checkbox props of a table header. `on_select_page` receives the wanted
/// page state (`true` selects the page, `false` deselects it).
#[derive(Properties, Clone, PartialEq)]
pub struct SelectionPageCheckboxProps {
    pub checked: bool,
    #[prop_or_default]
    pub disabled: bool,
    #[prop_or_default]
    pub aria_label: Option<String>,
    pub on_select_page: Callback<bool>,
}

/// The header checkbox of a paged table: checked when the whole page is
/// selected, and reports the page state the user picked.
#[component]
pub fn SelectionPageCheckbox(props: &SelectionPageCheckboxProps) -> Html {
    let on_select_page = props.on_select_page.clone();
    let onchange = Callback::from(move |event: Event| {
        if let Some(target) = event.target_dyn_into::<web_sys::HtmlInputElement>() {
            on_select_page.emit(target.checked());
        }
    });
    html! {
        <span class="tp__selection-checkbox" onclick={Callback::from(|e: MouseEvent| e.stop_propagation())}>
            <Checkbox checked={props.checked} disabled={props.disabled} aria_label={props.aria_label.clone()}
                onchange={onchange} />
        </span>
    }
}
