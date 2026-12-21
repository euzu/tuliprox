//! The bar above a paged table while rows are selected: the selection
//! count, an optional "select all matches" switch, a clear button, and
//! the caller's own action buttons as children.

use crate::app::components::TextButton;
use yew::prelude::*;

/// Props of the bulk action bar. `count_label` is the rendered selection
/// count; the bar owns no selection state.
#[derive(Properties, Clone, PartialEq)]
pub struct BulkActionBarProps {
    pub count_label: String,
    /// Label of the "select all matches" button; shown only when set.
    #[prop_or_default]
    pub select_all_label: Option<String>,
    #[prop_or_default]
    pub on_select_all_matches: Callback<()>,
    pub clear_label: String,
    pub on_clear: Callback<()>,
    #[prop_or_default]
    pub children: Html,
}

/// Selection count, selection-mode switch, clear button, then the
/// caller's bulk actions.
#[component]
pub fn BulkActionBar(props: &BulkActionBarProps) -> Html {
    let on_select_all = {
        let on_select_all_matches = props.on_select_all_matches.clone();
        Callback::from(move |_name: String| on_select_all_matches.emit(()))
    };
    let on_clear = {
        let on_clear = props.on_clear.clone();
        Callback::from(move |_name: String| on_clear.emit(()))
    };
    html! {
        <div class="tp__selection-bar" role="toolbar">
            <span class="tp__selection-bar__count">{ &props.count_label }</span>
            if let Some(select_all_label) = &props.select_all_label {
                <TextButton name="select_all_matches" title={select_all_label.clone()} onclick={on_select_all} />
            }
            <TextButton name="clear_selection" title={props.clear_label.clone()} onclick={on_clear} />
            <span class="tp__selection-bar__actions">{ props.children.clone() }</span>
        </div>
    }
}
