use crate::{
    app::components::{
        popup_menu::PopupMenuPlacement, AppIcon, DropDownIconButton, DropDownOption, DropDownSelection, IconButton,
    },
    hooks::{is_text_input_focused, use_key_down},
    html_if,
    i18n::use_translation,
};
use gloo_timers::callback::Timeout;
use shared::model::SearchRequest;
use std::rc::Rc;
use web_sys::HtmlInputElement;
use yew::prelude::*;

/// Same gap as `Select`, so the search field menu lines up like every other attached list.
const SEARCH_POPUP_GAP_PX: f64 = 2.0;

const DEBOUNCE_TIMEOUT_MS: u32 = 500;

/// Emits the search of the field; the flag marks an explicit submit (Enter).
type SearchEmitter = Rc<dyn Fn(Option<Rc<Vec<String>>>, bool)>;

enum RegexState {
    Active,
    Inactive,
    Invalid,
}

#[derive(Properties, Clone, PartialEq, Debug)]
pub struct SearchProps {
    #[prop_or_default]
    pub class: String,
    #[prop_or_default]
    pub options: Option<Rc<Vec<DropDownOption>>>,
    /// Whether several fields can be searched at once. A single one is named in front of the text.
    #[prop_or(true)]
    pub multi_fields: bool,
    pub onsearch: Option<Callback<SearchRequest>>,
    /// Called, besides `onsearch`, with the request of an explicit submit (Enter) of a valid, non-empty search.
    #[prop_or_default]
    pub on_submit: Option<Callback<SearchRequest>>,
    #[prop_or_default]
    pub on_fields_change: Option<Callback<Option<Rc<Vec<String>>>>>,
    #[prop_or(3)]
    pub min_length: usize,
    /// Offers the regular expression mode; off where the server only matches plain text.
    #[prop_or(true)]
    pub regex: bool,
    /// Regular expression mode of `value`.
    #[prop_or_default]
    pub value_is_regex: bool,
    /// Text put into the field, with the mode `value_is_regex`, whenever this prop changes (for
    /// example by a deep link). Typing is not affected by it.
    #[prop_or_default]
    pub value: Option<String>,
}

#[component]
pub fn Search(props: &SearchProps) -> Html {
    let translate = use_translation();
    let search_fields = use_state(|| {
        // Preselected options (e.g. restored from local storage) apply immediately.
        props.options.as_ref().and_then(|options| {
            let selected: Vec<String> =
                options.iter().filter(|option| option.selected).map(|option| option.id.clone()).collect();
            if selected.is_empty() {
                None
            } else {
                Some(Rc::new(selected))
            }
        })
    });
    let input_ref = use_node_ref();
    let invalid_search = use_state(|| false);
    let regex_active = use_state(|| RegexState::Inactive);

    // Global '/' shortcut focuses the search input
    {
        let input = input_ref.clone();
        use_key_down((), move |event: &KeyboardEvent| {
            if event.key() == "/" && !is_text_input_focused(event) {
                if let Some(input) = input.cast::<HtmlInputElement>() {
                    event.prevent_default();
                    let _ = input.focus();
                }
            }
        });
    }

    {
        let input = input_ref.clone();
        let regex_active = regex_active.clone();
        let value_is_regex = props.value_is_regex;
        use_effect_with(props.value.clone(), move |value| {
            if let (Some(value), Some(input)) = (value, input.cast::<HtmlInputElement>()) {
                input.set_value(value);
                regex_active.set(if value_is_regex { RegexState::Active } else { RegexState::Inactive });
            }
            || ()
        });
    }

    let handle_regex_click = {
        let regex_active = regex_active.clone();
        let input = input_ref.clone();
        Callback::from(move |_: (String, MouseEvent)| match *regex_active {
            RegexState::Active | RegexState::Invalid => {
                regex_active.set(RegexState::Inactive);
            }
            RegexState::Inactive => {
                if let Some(input) = input.cast::<HtmlInputElement>() {
                    let text = input.value();
                    if shared::model::REGEX_CACHE.get_or_compile(&text).is_ok() {
                        regex_active.set(RegexState::Active);
                    } else {
                        regex_active.set(RegexState::Invalid);
                    }
                    shared::model::REGEX_CACHE.sweep();
                }
            }
        })
    };

    let debounce_timeout = use_mut_ref(|| None::<Timeout>);

    let emit_search: SearchEmitter = {
        let on_search = props.onsearch.clone();
        let on_submit = props.on_submit.clone();
        let min_length = props.min_length;
        let invalid_search = invalid_search.clone();
        let input = input_ref.clone();
        let regex = regex_active.clone();
        Rc::new(move |selected_fields: Option<Rc<Vec<String>>>, submit: bool| {
            invalid_search.set(false);
            if let Some(cb_search) = on_search.as_ref() {
                if let Some(input) = input.cast::<HtmlInputElement>() {
                    let text = input.value();
                    if text.len() >= min_length {
                        let request = if matches!(*regex, RegexState::Inactive) {
                            Some(SearchRequest::Text(text, selected_fields))
                        } else if shared::model::REGEX_CACHE.get_or_compile(&text).is_ok() {
                            regex.set(RegexState::Active);
                            Some(SearchRequest::Regexp(text, selected_fields))
                        } else {
                            regex.set(RegexState::Invalid);
                            None
                        };
                        if let Some(request) = request {
                            if let Some(on_submit) = on_submit.as_ref().filter(|_| submit) {
                                on_submit.emit(request.clone());
                            }
                            cb_search.emit(request);
                        }
                    } else if text.is_empty() {
                        cb_search.emit(SearchRequest::Clear);
                    } else {
                        invalid_search.set(true);
                    }
                }
            }
        })
    };

    let handle_key_down = {
        let emit_search = emit_search.clone();
        let search_fields = search_fields.clone();
        let debounce_timeout = debounce_timeout.clone();
        Callback::from(move |e: KeyboardEvent| {
            if let Some(timeout) = debounce_timeout.borrow_mut().take() {
                timeout.cancel();
            }

            if e.code() == "Enter" {
                emit_search((*search_fields).clone(), true);
            } else {
                let emit_search = emit_search.clone();
                let selected_fields = (*search_fields).clone();
                *debounce_timeout.borrow_mut() = Some(Timeout::new(DEBOUNCE_TIMEOUT_MS, move || {
                    emit_search(selected_fields, false);
                }));
            }
        })
    };

    let handle_options_click = {
        let search_fields = search_fields.clone();
        let emit_search = emit_search.clone();
        let on_fields_change = props.on_fields_change.clone();
        Callback::from(move |(_name, selections)| {
            // The waiting search still knows the fields before this choice.
            if let Some(timeout) = debounce_timeout.borrow_mut().take() {
                timeout.cancel();
            }
            let selected = match selections {
                DropDownSelection::Empty => None,
                DropDownSelection::Multi(options) => Some(Rc::new(options)),
                DropDownSelection::Single(option) => Some(Rc::new(vec![option])),
            };
            search_fields.set(selected.clone());
            if let Some(cb_fields) = on_fields_change.as_ref() {
                cb_fields.emit(selected.clone());
            }
            emit_search(selected, false);
        })
    };

    let single_field = (!props.multi_fields)
        .then(|| {
            let id = search_fields.as_ref()?.first()?;
            props.options.as_ref()?.iter().find(|option| option.id == *id).map(|option| option.label.clone())
        })
        .flatten();

    // The menu attaches to the bordered field, not to the button inside it, like `Select`.
    let field_ref = use_node_ref();

    html! {
        <div class={classes!("tp__search", if *invalid_search { "invalid" } else { "" })}>
            <div class="tp__search-wrapper" ref={field_ref.clone()}>
               <AppIcon name="Search" />
               { single_field.map_or_else(Html::default, |label| html! { <span class="tp__search-field">{ label }</span> }) }
                <input ref={input_ref.clone()} type="text"
                    name="search"
                    autocomplete={"on"}
                    placeholder={translate.t("LABEL.SEARCH")}
                    aria-label={translate.t("LABEL.SEARCH")}
                    aria-invalid={(*invalid_search || matches!(*regex_active, RegexState::Invalid)).to_string()}
                    onkeydown={handle_key_down}
                    />
                if props.regex {
                <IconButton class={match *regex_active {
                    RegexState::Active => "option-active",
                    RegexState::Invalid => "option-invalid",
                    RegexState::Inactive => ""}}
                 name="regex" icon="Regexp"
                 hint={translate.t("LABEL.REGEXP")}
                 aria_label={translate.t("LABEL.REGEXP")}
                 onclick={handle_regex_click} />
                }
                {
                  html_if!(
                    props.options.is_some(),
                     {
                      <DropDownIconButton multi_select={props.multi_fields}
                        class={if search_fields.as_ref().is_some_and(|fields| !fields.is_empty()) { "option-active" } else { "" }}
                        aria_label={translate.t("LABEL.SEARCH_FIELDS")}
                        close_on_resize=true
                        popup_placement={PopupMenuPlacement::BottomEndFlip}
                        popup_gap={Some(SEARCH_POPUP_GAP_PX)}
                        popup_class={classes!("tp__popup-menu--select")}
                        width_anchor_ref={Some(field_ref.clone())}
                        options={props.options.as_ref().unwrap().clone()} name="fields" icon="Popup" on_select={handle_options_click} />
                     }
                  )
                }
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn search_fields_dropdown_is_labelled() {
        let source = include_str!("search.rs").split("#[cfg(test)]").next().unwrap();
        let dropdown = source.split("<DropDownIconButton").nth(1).expect("fields dropdown");
        assert!(dropdown.contains("aria_label={translate.t(\"LABEL.SEARCH_FIELDS\")}"));
        let en: serde_json::Value =
            serde_json::from_str(include_str!("../../../public/assets/i18n/en.json")).expect("en.json");
        assert!(en["LABEL"]["SEARCH_FIELDS"].is_string(), "LABEL.SEARCH_FIELDS is missing from en.json");
    }
}
