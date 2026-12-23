use crate::app::components::AppIcon;
use std::rc::Rc;
use yew::prelude::*;

#[derive(Properties, PartialEq, Clone)]
pub struct RadioButtonGroupProps {
    pub options: Rc<Vec<String>>,
    pub selected: Rc<Vec<String>>,
    pub on_select: Callback<Rc<Vec<String>>>,
    #[prop_or_default]
    pub labels: Option<Rc<Vec<String>>>, // optional localized labels, same length as options
    #[prop_or_default]
    pub disabled_options: Option<Rc<Vec<String>>>,
    #[prop_or(false)]
    pub multi_select: bool,
    #[prop_or(false)]
    pub none_allowed: bool,
    #[prop_or(false)]
    pub wrap: bool,
    #[prop_or(false)]
    pub disabled: bool,
}

/// One choice reads as a track with a raised part. Several choices, or many options that wrap, read as pills.
fn radio_button_group_classes(wrap: bool, multi_select: bool) -> Classes {
    classes!(
        "tp__radio-button-group",
        if wrap || multi_select { "tp__radio-button-group--pills" } else { "tp__radio-button-group--track" }
    )
}

#[component]
pub fn RadioButtonGroup(props: &RadioButtonGroupProps) -> Html {
    let selections = use_state(|| props.selected.clone());

    {
        let set_selections = selections.clone();
        use_effect_with(props.selected.clone(), move |selected| {
            set_selections.set(selected.clone());
        });
    }

    let on_click = {
        let on_change = props.on_select.clone();
        let set_selections = selections.clone();
        let multiselect = props.multi_select;
        let none_allowed = props.none_allowed;
        let disabled = props.disabled;

        Callback::from(move |value: String| {
            if disabled {
                return;
            }
            let mut sel_list = (*set_selections).as_ref().clone();
            let is_selected = sel_list.contains(&value);

            if multiselect {
                // Multi-Select logic
                if is_selected {
                    // If none_allowed is false, the last selections remains
                    if none_allowed || sel_list.len() > 1 {
                        sel_list.retain(|v| v != &value);
                    }
                } else {
                    sel_list.push(value.clone());
                }
            } else {
                // Single-Select logic
                if is_selected {
                    // If none_allowed active, clear allowed
                    if none_allowed {
                        sel_list.clear();
                    }
                } else {
                    sel_list.clear();
                    sel_list.push(value.clone());
                }
            }
            let list = Rc::new(sel_list);
            set_selections.set(list.clone());
            on_change.emit(list);
        })
    };

    let display_label = |option: &String| -> String {
        if let Some(labels) = &props.labels {
            if let Some(pos) = props.options.iter().position(|o| o == option) {
                if let Some(label) = labels.get(pos) {
                    return label.clone();
                }
            }
        }
        option.clone()
    };

    let class = radio_button_group_classes(props.wrap, props.multi_select);

    html! {
        <div {class} role="group">
            { for props.options.iter().map(|option| {
                let is_selected = (*selections).contains(option);
                let is_disabled = props.disabled
                    || props.disabled_options.as_ref().is_some_and(|disabled| disabled.contains(option));
                let onclick = {
                    let on_click = on_click.clone();
                    let option = option.clone();
                    Callback::from(move |event: MouseEvent| {
                        event.prevent_default();
                        event.stop_propagation();
                        on_click.emit(option.clone());
                    })
                };
                html! {
                    <button
                        key={option.clone()}
                        type="button"
                        class={classes!(
                            "tp__radio-button-group__option",
                            is_selected.then_some("tp__radio-button-group__selected")
                        )}
                        disabled={is_disabled}
                        aria-pressed={is_selected.to_string()}
                        {onclick}
                    >
                        if props.multi_select && is_selected {
                            <AppIcon name="CheckMark" />
                        }
                        <span>{ display_label(option) }</span>
                    </button>
                }
            }) }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::radio_button_group_classes;

    #[test]
    fn one_choice_is_a_track_and_everything_else_are_pills() {
        assert_eq!(
            radio_button_group_classes(false, false).to_string(),
            "tp__radio-button-group tp__radio-button-group--track"
        );
        for (wrap, multi_select) in [(true, false), (false, true), (true, true)] {
            assert_eq!(
                radio_button_group_classes(wrap, multi_select).to_string(),
                "tp__radio-button-group tp__radio-button-group--pills"
            );
        }
    }
}
