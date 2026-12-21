//! A regex filter field: a pattern input plus a selector for the field
//! the pattern runs against. The pattern is validated in the browser and
//! the compile error shows at the input, so an invalid pattern never
//! reaches a caller as a filter.

use crate::app::components::{input::Input, selection_first_owned, DropDownOption, Select};
use std::rc::Rc;
use yew::prelude::*;

/// The value of a [`RegexSelectField`]: pattern text and target id.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RegexSelectValue {
    pub pattern: String,
    pub target: String,
}

/// The compile error of `pattern`, or `None` when it compiles. An empty
/// pattern is valid and means "no regex filter".
pub fn regex_validation_error(pattern: &str) -> Option<String> {
    if pattern.is_empty() {
        return None;
    }
    regex::Regex::new(pattern).err().map(|err| err.to_string())
}

/// Props of the regex select field. `targets` carries the caller's target
/// options with their ids; the field stays free of any one caller's enum.
#[derive(Properties, Clone, PartialEq)]
pub struct RegexSelectFieldProps {
    #[prop_or_default]
    pub label: Option<String>,
    #[prop_or_default]
    pub placeholder: Option<String>,
    pub pattern: String,
    pub target: String,
    pub targets: Rc<Vec<DropDownOption>>,
    pub on_change: Callback<RegexSelectValue>,
}

/// Pattern input and target selector side by side, with the validation
/// error at the input.
#[component]
pub fn RegexSelectField(props: &RegexSelectFieldProps) -> Html {
    let error = regex_validation_error(&props.pattern);

    let on_pattern = {
        let on_change = props.on_change.clone();
        let target = props.target.clone();
        Callback::from(move |pattern: String| {
            on_change.emit(RegexSelectValue { pattern, target: target.clone() });
        })
    };
    let on_target = {
        let on_change = props.on_change.clone();
        let pattern = props.pattern.clone();
        Callback::from(move |(_name, selection): (String, crate::app::components::DropDownSelection)| {
            if let Some(target) = selection_first_owned(selection) {
                on_change.emit(RegexSelectValue { pattern: pattern.clone(), target });
            }
        })
    };

    html! {
        <div class="tp__regex-select-field">
            <Input name="regex_select_pattern" label={props.label.clone()} placeholder={props.placeholder.clone()}
                value={props.pattern.clone()} error={error} on_change={Some(on_pattern)} />
            <Select name="regex_select_target" options={props.targets.clone()} on_select={on_target} />
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regex_validation_error_accepts_empty_and_valid_patterns() {
        assert_eq!(regex_validation_error(""), None);
        assert_eq!(regex_validation_error("^Sport.*HD$"), None);
        assert_eq!(regex_validation_error(r"^\d+$"), None);
    }

    #[test]
    fn regex_validation_error_rejects_invalid_patterns() {
        assert!(regex_validation_error("(").is_some());
        assert!(regex_validation_error("[unclosed").is_some());
        assert!(regex_validation_error("*leading").is_some());
    }

    #[test]
    fn regex_select_value_carries_pattern_and_target() {
        let value = RegexSelectValue { pattern: "^Sport".to_string(), target: "group".to_string() };
        assert_eq!(value.pattern, "^Sport");
        assert_eq!(value.target, "group");
    }
}
