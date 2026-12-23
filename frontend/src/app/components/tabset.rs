use crate::app::components::{AppIcon, Panel};
use shared::utils::Internable;
use std::rc::Rc;
use wasm_bindgen::JsCast;
use web_sys::{Element, HtmlElement};
use yew::prelude::*;

#[derive(Clone, Debug, PartialEq)]
pub struct TabItem {
    pub id: String,
    pub title: String,
    pub icon: String,
    pub children: Html,
    pub active_class: Option<String>,
    pub inactive_class: Option<String>,
    /// Optional count shown after the title.
    pub badge: Option<String>,
}

#[derive(Properties, Clone, PartialEq)]
pub struct TabSetProps {
    pub tabs: Rc<Vec<TabItem>>,
    #[prop_or_default]
    pub class: String,
    #[prop_or_default]
    pub active_tab: Option<String>,
    #[prop_or_default]
    pub on_tab_change: Option<Callback<String>>,
    /// Shows the tabs as a list beside the content on wide screens. For pages with many tabs.
    #[prop_or_default]
    pub side: bool,
}

/// Scrolls the strip so that its active tab is in the middle. The page itself never moves.
fn center_active_tab(header: &HtmlElement) {
    let Ok(Some(tab)) = header.query_selector("[aria-selected=\"true\"]") else {
        return;
    };
    let (outer, inner) = (header.get_bounding_client_rect(), tab.get_bounding_client_rect());
    let to_middle = |outer_start: f64, outer_size: f64, inner_start: f64, inner_size: f64| {
        #[allow(clippy::cast_possible_truncation)]
        let distance = (inner_start + inner_size / 2.0 - outer_start - outer_size / 2.0).round() as i32;
        distance
    };
    // Added to the current position, this also works from right to left, where positions are negative.
    header.set_scroll_left(header.scroll_left() + to_middle(outer.left(), outer.width(), inner.left(), inner.width()));
    header.set_scroll_top(header.scroll_top() + to_middle(outer.top(), outer.height(), inner.top(), inner.height()));
}

#[component]
pub fn TabSet(props: &TabSetProps) -> Html {
    let active_tab = use_state(|| {
        props.active_tab.clone().or_else(|| props.tabs.first().map(|tab| tab.id.clone())).unwrap_or_default()
    });

    // Update active tab when prop changes
    {
        let active_tab_state = active_tab.clone();
        let prop_active = props.active_tab.clone();
        use_effect_with(prop_active, move |new_active| {
            if let Some(new_tab) = new_active {
                if &*active_tab_state != new_tab {
                    active_tab_state.set(new_tab.clone());
                }
            }
        });
    }

    let handle_tab_click = {
        let active_tab_state = active_tab.clone();
        let on_change = props.on_tab_change.clone();
        Callback::from(move |tab_id: String| {
            active_tab_state.set(tab_id.clone());
            if let Some(callback) = &on_change {
                callback.emit(tab_id);
            }
        })
    };

    let header_ref = use_node_ref();
    {
        let header_ref = header_ref.clone();
        use_effect_with((*active_tab).clone(), move |_| {
            if let Some(header) = header_ref.cast::<HtmlElement>() {
                center_active_tab(&header);
            }
        });
    }

    // Arrow/Home/End keyboard navigation over the tablist
    let handle_header_keydown = {
        let tabs = props.tabs.clone();
        let active_tab = active_tab.clone();
        let handle_tab_click = handle_tab_click.clone();
        Callback::from(move |event: KeyboardEvent| {
            let count = tabs.len();
            if count == 0 {
                return;
            }
            let current = tabs.iter().position(|t| t.id == *active_tab).unwrap_or(0);
            let next = match event.key().as_str() {
                "ArrowRight" | "ArrowDown" => Some((current + 1) % count),
                "ArrowLeft" | "ArrowUp" => Some((current + count - 1) % count),
                "Home" => Some(0),
                "End" => Some(count - 1),
                _ => None,
            };
            if let Some(idx) = next {
                event.prevent_default();
                let tab = event
                    .current_target()
                    .and_then(|header| header.dyn_into::<Element>().ok())
                    .and_then(|header| header.children().item(u32::try_from(idx).unwrap_or_default()))
                    .and_then(|tab| tab.dyn_into::<HtmlElement>().ok());
                if let Some(tab) = tab {
                    let _ = tab.focus();
                }
                handle_tab_click.emit(tabs[idx].id.clone());
            }
        })
    };

    let render_tab_buttons = {
        let tabs = props.tabs.clone();
        let active_tab_id = (*active_tab).clone();
        let handle_click = handle_tab_click.clone();
        let render_tab_button = |tab: &TabItem| {
            let tab_id = tab.id.clone();
            let is_active = tab_id == active_tab_id;
            let click_handler = handle_click.clone();

            let state_class = if is_active { tab.active_class.clone() } else { tab.inactive_class.clone() };
            let onclick = Callback::from(move |event: MouseEvent| {
                event.prevent_default();
                event.stop_propagation();
                click_handler.emit(tab_id.clone());
            });

            html! {
                <button
                    key={tab.id.clone()}
                    type="button"
                    role="tab"
                    aria-selected={is_active.to_string()}
                    tabindex={if is_active { "0" } else { "-1" }}
                    class={classes!("tp__tab-set__tab", is_active.then_some("tp__tab-set__tab--active"), state_class)}
                    {onclick}
                >
                    if !tab.icon.is_empty() {
                        <AppIcon name={tab.icon.clone()} />
                    }
                    <span class="tp__tab-set__tab-title">{ tab.title.clone() }</span>
                    if let Some(badge) = tab.badge.as_ref() {
                        <span class="tp__tab-set__tab-badge">{ badge.clone() }</span>
                    }
                </button>
            }
        };

        html! {
            <div ref={header_ref} class="tp__tab-set__header" role="tablist" onkeydown={handle_header_keydown.clone()}>
                for tab in tabs.iter() {
                    { render_tab_button(tab) }
                }
            </div>
        }
    };

    let render_tab_content = {
        let tabs = props.tabs.clone();
        let active_tab_id = (*active_tab).clone().intern();

        html! {
            <div class="tp__tab-set__body">
                for tab in tabs.iter() {
                    <Panel
                        key={tab.id.clone()}
                        class="tp__tab-set__panel"
                        value={tab.id.clone().intern()}
                        active={active_tab_id.clone()}
                    >
                        { tab.children.clone() }
                    </Panel>
                }
            </div>
        }
    };

    html! {
        <div class={classes!("tp__tab-set", props.side.then_some("tp__tab-set--side"), props.class.clone())}>
            { render_tab_buttons }
            { render_tab_content }
        </div>
    }
}
