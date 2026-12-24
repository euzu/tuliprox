//! Small dialogs of the failover groups page: a name prompt and a list picker.

use super::selector_table::{build_selector, selector_criteria, SelectorKind};
use crate::{
    app::components::{
        input::Input, select::Select, selection_first, AutocompleteInput, AutocompleteOption, CustomDialog,
        DropDownOption, DropDownSelection, FieldLabel, NoContent, TextButton,
    },
    edit_field_text, generate_form_reducer,
    i18n::use_translation,
    use_default_form_reducer,
    utils::in_body,
};
use shared::model::{compile_selector_regex, MemberSelectorDto};
use std::rc::Rc;
use yew::prelude::*;

/// Form data of the name prompt; the type name is the prefix of the field id used for labels and explanations.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NewFailoverGroup {
    pub name: String,
}

generate_form_reducer!(
    state: NewFailoverGroupFormState { form: NewFailoverGroup },
    action_name: NewFailoverGroupFormAction,
    fields {
        Name => name: String,
    }
);

#[derive(Properties, PartialEq)]
pub struct NameDialogProps {
    pub title: String,
    pub on_submit: Callback<String>,
    pub on_cancel: Callback<()>,
}

/// Asks for the name of a new manual group.
#[component]
pub fn NameDialog(props: &NameDialogProps) -> Html {
    let translate = use_translation();
    let form_state: UseReducerHandle<NewFailoverGroupFormState> =
        use_default_form_reducer!(NewFailoverGroupFormState { form: NewFailoverGroup::default() });
    let name = form_state.form.name.trim().to_string();
    let can_submit = !name.is_empty();

    let on_submit = {
        let on_submit = props.on_submit.clone();
        let name = name.clone();
        Callback::from(move |_: String| {
            if !name.is_empty() {
                on_submit.emit(name.clone());
            }
        })
    };
    let on_cancel = {
        let on_cancel = props.on_cancel.clone();
        Callback::from(move |_: String| on_cancel.emit(()))
    };
    let on_close = {
        let on_cancel = props.on_cancel.clone();
        Callback::from(move |()| on_cancel.emit(()))
    };

    in_body(html! {
        <CustomDialog open={true} modal={true} class={Some("tp__failover-groups__dialog".to_string())}
            close_on_backdrop_click={false} on_close={Some(on_close)} aria_label={Some(props.title.clone())}>
            <h2>{ &props.title }</h2>
            <div class="tp__failover-groups__dialog-body">
                { edit_field_text!(form_state, translate.t("LABEL.NAME"), name, NewFailoverGroupFormAction::Name) }
            </div>
            <div class="tp__dialog__toolbar">
                <TextButton class="secondary" name="cancel" icon="Cancel" title={translate.t("LABEL.CANCEL")}
                    onclick={on_cancel} />
                <TextButton class="primary" name="submit" icon="Ok" title={translate.t("LABEL.SUBMIT")}
                    disabled={!can_submit} onclick={on_submit} />
            </div>
        </CustomDialog>
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct PickerItem {
    pub id: String,
    pub label: String,
}

#[derive(Properties, PartialEq)]
pub struct PickerDialogProps {
    pub title: String,
    pub items: Vec<PickerItem>,
    pub on_pick: Callback<String>,
    pub on_cancel: Callback<()>,
}

/// Lets the user pick one entry of a list; the list scrolls inside the dialog.
#[component]
pub fn PickerDialog(props: &PickerDialogProps) -> Html {
    let translate = use_translation();
    let on_cancel = {
        let on_cancel = props.on_cancel.clone();
        Callback::from(move |_: String| on_cancel.emit(()))
    };
    let on_close = {
        let on_cancel = props.on_cancel.clone();
        Callback::from(move |()| on_cancel.emit(()))
    };

    in_body(html! {
        <CustomDialog open={true} modal={true} class={Some("tp__failover-groups__dialog".to_string())}
            close_on_backdrop_click={false} on_close={Some(on_close)} aria_label={Some(props.title.clone())}>
            <h2>{ &props.title }</h2>
            <ul class="tp__failover-groups__dialog-list">
                { for props.items.iter().map(|item| {
                    let onclick = {
                        let on_pick = props.on_pick.clone();
                        let id = item.id.clone();
                        Callback::from(move |_: MouseEvent| on_pick.emit(id.clone()))
                    };
                    html! {
                        <li key={item.id.clone()}>
                            <button type="button" class="tp__failover-groups__dialog-item" onclick={onclick}>
                                { &item.label }
                            </button>
                        </li>
                    }
                }) }
                if props.items.is_empty() {
                    <li class="tp__failover-groups__list-empty"><NoContent text={translate.t("LABEL.NO_CONTENT")} /></li>
                }
            </ul>
            <div class="tp__dialog__toolbar">
                <TextButton class="secondary" name="cancel" icon="Cancel" title={translate.t("LABEL.CANCEL")}
                    onclick={on_cancel} />
            </div>
        </CustomDialog>
    })
}

/// Returns the regex compile error message when `kind == SelectorKind::NameRegex` and the pattern is invalid.
pub fn rule_regex_error(kind: SelectorKind, value: &str) -> Option<String> {
    if kind == SelectorKind::NameRegex && !value.trim().is_empty() {
        compile_selector_regex(value).err().map(|err| err.to_string())
    } else {
        None
    }
}

/// Whether the rule form is valid and can be saved.
pub fn can_save_rule(kind: SelectorKind, input: &str, value: &str) -> bool {
    if value.trim().is_empty() {
        return false;
    }
    match kind {
        SelectorKind::StreamId => !input.trim().is_empty(),
        SelectorKind::NameRegex => compile_selector_regex(value).is_ok(),
        SelectorKind::Name | SelectorKind::Title | SelectorKind::Group | SelectorKind::EpgChannelId => true,
    }
}

fn initial_rule_fields(initial: Option<&MemberSelectorDto>) -> (SelectorKind, String, String) {
    let Some(selector) = initial else {
        return (SelectorKind::Name, String::new(), String::new());
    };
    let (kind, value) = selector_criteria(selector)
        .into_iter()
        .next()
        .map_or((SelectorKind::Name, String::new()), |(k, v)| (k, v.to_string()));
    (kind, selector.input.clone(), value)
}

#[derive(Properties, PartialEq)]
pub struct RuleDialogProps {
    pub title: String,
    pub initial: Option<MemberSelectorDto>,
    pub inputs: Rc<Vec<String>>,
    pub on_save: Callback<MemberSelectorDto>,
    pub on_cancel: Callback<()>,
}

/// Add or edit dialog for a manual failover group selector rule.
#[component]
pub fn RuleDialog(props: &RuleDialogProps) -> Html {
    let translate = use_translation();
    let (init_kind, init_input, init_value) = initial_rule_fields(props.initial.as_ref());
    let kind = use_state(|| init_kind);
    let input = use_state(|| init_input);
    let value = use_state(|| init_value);

    let regex_err = rule_regex_error(*kind, &value);
    let can_save = can_save_rule(*kind, &input, &value);

    let kind_options = Rc::new(
        SelectorKind::ALL
            .iter()
            .map(|opt| DropDownOption::new(opt.id(), html! { translate.t(opt.label_key()) }, *opt == *kind))
            .collect::<Vec<_>>(),
    );
    let on_kind = {
        let kind = kind.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| {
            if let Some(next) = selection_first(&selection).and_then(SelectorKind::from_id) {
                kind.set(next);
            }
        })
    };

    let needle = input.trim().to_ascii_lowercase();
    let input_suggestions: Vec<AutocompleteOption> = props
        .inputs
        .iter()
        .filter(|name| needle.is_empty() || name.to_ascii_lowercase().contains(&needle))
        .map(|name| AutocompleteOption { value: name.clone(), label: name.clone(), detail: None })
        .collect();
    let on_input = {
        let input = input.clone();
        Callback::from(move |next: String| input.set(next))
    };
    let on_value = {
        let value = value.clone();
        Callback::from(move |next: String| value.set(next))
    };

    let on_save = {
        let on_save = props.on_save.clone();
        let kind = *kind;
        let input = (*input).clone();
        let value = (*value).clone();
        Callback::from(move |_: String| {
            if can_save_rule(kind, &input, &value) {
                on_save.emit(build_selector(kind, &input, &value));
            }
        })
    };
    let on_cancel = {
        let on_cancel = props.on_cancel.clone();
        Callback::from(move |_: String| on_cancel.emit(()))
    };
    let on_close = {
        let on_cancel = props.on_cancel.clone();
        Callback::from(move |()| on_cancel.emit(()))
    };

    in_body(html! {
        <CustomDialog open={true} modal={true} class={Some("tp__failover-groups__dialog".to_string())}
            close_on_backdrop_click={false} on_close={Some(on_close)} aria_label={Some(props.title.clone())}>
            <h2>{ &props.title }</h2>
            <div class="tp__failover-groups__dialog-body">
                <div class="tp__form-field tp__form-field__text">
                    <FieldLabel label={translate.t("LABEL.FAILOVER_GROUPS_RULE_KIND")}
                        field_id="FAILOVER_RULE.KIND"/>
                    <Select name="FAILOVER_RULE.KIND" aria_label={Some(translate.t("LABEL.FAILOVER_GROUPS_RULE_KIND"))} multi_select={false} on_select={on_kind}
                        options={kind_options}/>
                </div>
                <div class="tp__form-field tp__form-field__text">
                    <AutocompleteInput
                        name="input"
                        field_id={Some("FAILOVER_RULE.INPUT".to_string())}
                        label={Some(translate.t("LABEL.FAILOVER_GROUPS_COL_INPUT"))}
                        value={(*input).clone()}
                        placeholder={(*kind != SelectorKind::StreamId)
                            .then(|| translate.t("LABEL.FAILOVER_GROUPS_RULE_ANY_INPUT"))}
                        required={*kind == SelectorKind::StreamId}
                        suggestions={input_suggestions}
                        on_query={on_input.clone()}
                        on_select={on_input}
                    />
                </div>
                <div class="tp__form-field tp__form-field__text">
                    <Input
                        name="value"
                        field_id={Some("FAILOVER_RULE.VALUE".to_string())}
                        label={Some(translate.t("LABEL.FAILOVER_GROUPS_COL_RULE_VALUE"))}
                        value={(*value).clone()}
                        required={true}
                        error={regex_err}
                        on_change={Some(on_value)}
                    />
                </div>
            </div>
            <div class="tp__dialog__toolbar">
                <TextButton class="secondary" name="cancel" icon="Cancel" title={translate.t("LABEL.CANCEL")}
                    onclick={on_cancel} />
                <TextButton class="primary" name="save" icon="Save" title={translate.t("LABEL.SAVE")}
                    disabled={!can_save} onclick={on_save} />
            </div>
        </CustomDialog>
    })
}
