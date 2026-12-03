use crate::app::components::TextButton;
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

fn radio_button_group_classes(wrap: bool) -> Classes {
    classes!("tp__radio-button-group", wrap.then_some("tp__radio-button-group--wrap"),)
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

    let class = radio_button_group_classes(props.wrap);

    html! {
        <div {class}>
            { for props.options.iter().map(|option| {
                let is_selected = (*selections).contains(option);
                let is_disabled = props.disabled
                    || props.disabled_options.as_ref().is_some_and(|disabled| disabled.contains(option));
                let class = if is_selected { "tp__radio-button-group__selected" } else { "" };
                let onclick = on_click.clone();
                let label = display_label(option);
                html! {
                    <TextButton {onclick} class={class} disabled={is_disabled} name={ option.clone() } title={ label } />
                }
            }) }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::radio_button_group_classes;

    #[test]
    fn radio_button_group_classes_default_layout() {
        let classes = radio_button_group_classes(false);
        assert_eq!(classes.to_string(), "tp__radio-button-group");
    }

    #[test]
    fn radio_button_group_classes_wrap_layout() {
        let classes = radio_button_group_classes(true);
        assert_eq!(classes.to_string(), "tp__radio-button-group tp__radio-button-group--wrap");
    }
}
