use crate::{
    app::components::{
        select::Select, selection_first, Card, DropDownOption, DropDownSelection, SourceEditorContext, TextButton,
    },
    config_field_bool, config_field_child, edit_field_bool, edit_field_number_i16, generate_form_reducer,
    i18n::use_translation,
};
use shared::model::EpgSourceDto;
use std::rc::Rc;
use yew::{component, html, use_context, use_reducer, Callback, Html, Properties, UseReducerHandle};

const LABEL_EPG_SOURCE: &str = "LABEL.EPG_SOURCE";
const HINT_NO_SOURCES: &str = "MESSAGES.EPG_SOURCE_NONE_DEFINED";
const LABEL_EPG_PRIORITY: &str = "LABEL.PRIORITY";
const LABEL_EPG_LOGO_OVERRIDE: &str = "LABEL.EPG_LOGO_OVERRIDE";

generate_form_reducer!(
    state: EpgSourceFormState { form: EpgSourceDto },
    action_name: EpgSourceFormAction,
    fields {
        Source => source: Option<String>,
        Priority => priority: i16,
        LogoOverride => logo_override: bool,
    }
);

/// The link to store, `None` while no source is chosen. The settings of the guide belong to the named source.
fn submitted_source(form: &EpgSourceDto) -> Option<EpgSourceDto> {
    form.link_name().map(|name| EpgSourceDto {
        source: Some(name.to_string()),
        priority: form.priority,
        logo_override: form.logo_override,
        ..EpgSourceDto::default()
    })
}

#[derive(Properties, PartialEq, Clone)]
pub struct EpgSourceItemFormProps {
    pub on_submit: Callback<EpgSourceDto>,
    pub on_cancel: Callback<()>,
    #[prop_or_default]
    pub initial: Option<EpgSourceDto>,
    #[prop_or(false)]
    pub readonly: bool,
}

#[component]
pub fn EpgSourceItemForm(props: &EpgSourceItemFormProps) -> Html {
    let translate = use_translation();

    let form_state: UseReducerHandle<EpgSourceFormState> =
        use_reducer(|| EpgSourceFormState { form: props.initial.clone().unwrap_or_default(), modified: false });

    let handle_submit = {
        let form_state = form_state.clone();
        let on_submit = props.on_submit.clone();
        Callback::from(move |_| {
            if let Some(source) = submitted_source(&form_state.form) {
                on_submit.emit(source);
            }
        })
    };

    let handle_cancel = {
        let on_cancel = props.on_cancel.clone();
        Callback::from(move |_| {
            on_cancel.emit(());
        })
    };

    let link = form_state.form.link_name().map(ToString::to_string);
    let editor = use_context::<SourceEditorContext>();
    let names = editor.as_ref().map(|editor| Rc::clone(&editor.other_epg_sources)).unwrap_or_default();
    let options = {
        // A link to a source that does not exist stays visible.
        let unknown = link.iter().filter(|name| !names.contains(name));
        let named = names.iter().chain(unknown);
        let named = named.map(|name| DropDownOption::new(name, html! { name.clone() }, link.as_ref() == Some(name)));
        Rc::new(named.collect::<Vec<_>>())
    };
    let on_source = {
        let form_state = form_state.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| {
            let name = selection_first(&selection).filter(|name| !name.is_empty()).map(ToString::to_string);
            form_state.dispatch(EpgSourceFormAction::Source(name));
        })
    };
    html! {
        <Card class="tp__config-view__card tp__item-form">
            if props.readonly {
                { config_field_child!(translate.t(LABEL_EPG_SOURCE), "EPG_SOURCE.SOURCE", { html! { <span class="tp__form-field__value">{link.clone().unwrap_or_default()}</span> } }) }
                { config_field_child!(translate.t(LABEL_EPG_PRIORITY), "EPG_SOURCE.PRIORITY", { html! { <span class="tp__form-field__value">{form_state.form.priority.to_string()}</span> } }) }
                { config_field_bool!(form_state.form, translate.t(LABEL_EPG_LOGO_OVERRIDE), logo_override) }
            } else {
                if options.is_empty() {
                    <p>{translate.t(HINT_NO_SOURCES)}</p>
                } else {
                    { config_field_child!(translate.t(LABEL_EPG_SOURCE), "EPG_SOURCE.SOURCE", {
                        html! { <Select name="epg_source" aria_label={Some(translate.t(LABEL_EPG_SOURCE))} multi_select={false} on_select={on_source} options={options.clone()} /> }
                    })}
                }
                { edit_field_number_i16!(form_state, translate.t(LABEL_EPG_PRIORITY), priority, EpgSourceFormAction::Priority) }
                { edit_field_bool!(form_state, translate.t(LABEL_EPG_LOGO_OVERRIDE), logo_override, EpgSourceFormAction::LogoOverride) }
            }

            <div class="tp__form-page__toolbar">
                <TextButton
                    class="secondary"
                    name="cancel_epg_source"
                    icon="Cancel"
                    title={translate.t("LABEL.CANCEL")}
                    onclick={handle_cancel}
                />
                if !props.readonly {
                    <TextButton
                        class="primary"
                        name="submit_epg_source"
                        icon="Accept"
                        title={translate.t("LABEL.SUBMIT")}
                        onclick={handle_submit}
                    />
                }
            </div>
        </Card>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_link_to_a_named_source_is_stored() {
        let own = EpgSourceDto { url: "https://example.invalid/x.xml".into(), priority: 2, ..EpgSourceDto::default() };
        assert_eq!(submitted_source(&own), None);
        let link = EpgSourceDto { source: Some("guide".into()), priority: 2, ..EpgSourceDto::default() };
        assert_eq!(submitted_source(&EpgSourceDto { source: Some(" guide ".into()), ..own }), Some(link));
    }
}
