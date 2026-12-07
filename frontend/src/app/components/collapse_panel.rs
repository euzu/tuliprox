use crate::{app::components::AppIcon, i18n::use_translation};
use yew::prelude::*;

#[derive(Properties, Clone, PartialEq, Debug)]
pub struct CollapsePanelProps {
    #[prop_or(true)]
    pub expanded: bool,
    #[prop_or_default]
    pub title: String,
    #[prop_or_default]
    pub title_content: Option<Html>,
    /// Accessible name of the panel for the toggle; defaults to `title`. Set it when the title is
    /// given as `title_content`.
    #[prop_or_default]
    pub label: Option<String>,
    pub children: Children,
    #[prop_or_default]
    pub class: String,
    #[prop_or_default]
    pub on_state_change: Callback<bool>,
}

#[component]
pub fn CollapsePanel(props: &CollapsePanelProps) -> Html {
    let translate = use_translation();
    let expanded = use_state(|| props.expanded);

    {
        let expanded = expanded.clone();
        use_effect_with(props.expanded, move |&prop_exp| {
            expanded.set(prop_exp);
            || ()
        });
    }

    let toggle = {
        let expanded = expanded.clone();
        let on_state_change = props.on_state_change.clone();
        Callback::from(move |()| {
            let new_state = !*expanded;
            expanded.set(new_state);
            on_state_change.emit(new_state);
        })
    };
    let toggle_label = match props.label.as_deref().or(Some(props.title.as_str()).filter(|title| !title.is_empty())) {
        Some(name) => format!("{name}: {}", translate.t("LABEL.EXPAND_COLLAPSE")),
        None => translate.t("LABEL.EXPAND_COLLAPSE"),
    };
    // The header can hold its own controls, so only the chevron is the keyboard toggle; a click on
    // the chevron reaches the header handler.
    let on_chevron_key = {
        let toggle = toggle.clone();
        Callback::from(move |event: KeyboardEvent| {
            if matches!(event.key().as_str(), "Enter" | " ") {
                event.prevent_default();
                toggle.emit(());
            }
        })
    };

    html! {
        <div class={classes!("tp__collapse-panel", if *expanded {"tp__expanded"} else {"tp__collapsed"}, props.class.clone())}>
            <div class="tp__collapse-panel__header" onclick={toggle.reform(|_: MouseEvent| ())}>
                <span class="tp__collapse-panel__header-title">
                    { props.title_content.clone().unwrap_or_else(|| html! { &props.title }) }
                </span>
                <span class="tp__collapse-panel__chevron" role="button" tabindex="0"
                    aria-expanded={(*expanded).to_string()} aria-label={toggle_label}
                    onkeydown={on_chevron_key}>
                    <AppIcon name="ChevronDown"/>
                </span>
            </div>
            <div /*ref={panel_ref} */class="tp__collapse-panel__body">
            { for props.children.iter() }
            </div>
        </div>
    }
}
