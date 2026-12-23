use crate::{
    app::components::{
        select::Select, selection_first, share_source, Card, DropDownOption, DropDownSelection, SourceEditorContext,
        TextButton,
    },
    config_field, config_field_bool, config_field_child, config_field_optional, edit_field_bool, edit_field_number_i16,
    edit_field_text, edit_field_text_option, generate_form_reducer,
    i18n::use_translation,
};
use shared::model::EpgSourceDto;
use std::rc::Rc;
use yew::{component, html, use_context, use_reducer, Callback, Html, Properties, UseReducerHandle};

const LABEL_EPG_SOURCE_URL: &str = "LABEL.EPG_SOURCE_URL";
const LABEL_EPG_SOURCE: &str = "LABEL.EPG_SOURCE";
const LABEL_OWN_URL: &str = "LABEL.EPG_SOURCE_OWN_URL";
const LABEL_SHARE: &str = "LABEL.EPG_SOURCE_SHARE";
const LABEL_EPG_PRIORITY: &str = "LABEL.PRIORITY";
const LABEL_EPG_LOGO_OVERRIDE: &str = "LABEL.EPG_LOGO_OVERRIDE";
const LABEL_CACHE_DURATION: &str = "LABEL.CACHE_DURATION";

generate_form_reducer!(
    state: EpgSourceFormState { form: EpgSourceDto },
    action_name: EpgSourceFormAction,
    fields {
        Source => source: Option<String>,
        Url => url: String,
        Priority => priority: i16,
        LogoOverride => logo_override: bool,
        CacheDuration => cache_duration: Option<String>,
    }
);

/// The source to store: a link carries only priority and logo choice, everything else belongs to the named source.
/// `None` while neither a named source is chosen nor a URL is entered.
fn submitted_source(form: &EpgSourceDto) -> Option<EpgSourceDto> {
    if let Some(name) = form.link_name() {
        return Some(EpgSourceDto {
            source: Some(name.to_string()),
            priority: form.priority,
            logo_override: form.logo_override,
            ..EpgSourceDto::default()
        });
    }
    (!form.url.trim().is_empty()).then(|| EpgSourceDto { source: None, ..form.clone() })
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
    let is_link = link.is_some();
    let editor = use_context::<SourceEditorContext>();
    let names = editor.as_ref().map(|editor| Rc::clone(&editor.other_epg_sources)).unwrap_or_default();
    let options = {
        let own = DropDownOption::new("", html! { translate.t(LABEL_OWN_URL) }, !is_link);
        // A link to a source that does not exist stays visible instead of looking like an own URL.
        let unknown = link.iter().filter(|name| !names.contains(name));
        let named = names.iter().chain(unknown);
        let named = named.map(|name| DropDownOption::new(name, html! { name.clone() }, link.as_ref() == Some(name)));
        Rc::new(std::iter::once(own).chain(named).collect::<Vec<_>>())
    };
    let on_source = {
        let form_state = form_state.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| {
            let name = selection_first(&selection).filter(|name| !name.is_empty()).map(ToString::to_string);
            form_state.dispatch(EpgSourceFormAction::Source(name));
        })
    };
    let shared = share_source(&form_state.form, &names).filter(|_| editor.is_some());
    let handle_share = {
        let on_submit = props.on_submit.clone();
        let shared = shared.clone();
        Callback::from(move |_| {
            if let (Some(editor), Some((named, link))) = (&editor, shared.clone()) {
                editor.add_epg_source.emit(named);
                on_submit.emit(link);
            }
        })
    };

    html! {
        <Card class="tp__config-view__card tp__item-form">
            if props.readonly {
                if let Some(name) = &link {
                    { config_field_child!(translate.t(LABEL_EPG_SOURCE), "EPG_SOURCE.SOURCE", { html! { <span class="tp__form-field__value">{name.clone()}</span> } }) }
                } else {
                    { config_field!(form_state.form, translate.t(LABEL_EPG_SOURCE_URL), url) }
                }
                { config_field_child!(translate.t(LABEL_EPG_PRIORITY), "EPG_SOURCE.PRIORITY", { html! { <span class="tp__form-field__value">{form_state.form.priority.to_string()}</span> } }) }
                { config_field_bool!(form_state.form, translate.t(LABEL_EPG_LOGO_OVERRIDE), logo_override) }
                if !is_link {
                    { config_field_optional!(form_state.form, translate.t(LABEL_CACHE_DURATION), cache_duration) }
                }
            } else {
                if options.len() > 1 {
                    { config_field_child!(translate.t(LABEL_EPG_SOURCE), "EPG_SOURCE.SOURCE", {
                        html! { <Select name="epg_source" multi_select={false} on_select={on_source} options={options} /> }
                    })}
                }
                if !is_link {
                    { edit_field_text!(form_state, translate.t(LABEL_EPG_SOURCE_URL), url, EpgSourceFormAction::Url) }
                }
                { edit_field_number_i16!(form_state, translate.t(LABEL_EPG_PRIORITY), priority, EpgSourceFormAction::Priority) }
                { edit_field_bool!(form_state, translate.t(LABEL_EPG_LOGO_OVERRIDE), logo_override, EpgSourceFormAction::LogoOverride) }
                if !is_link {
                    { edit_field_text_option!(form_state, translate.t(LABEL_CACHE_DURATION), cache_duration, EpgSourceFormAction::CacheDuration) }
                }
            }

            if !props.readonly && shared.is_some() {
                <TextButton
                    class="primary"
                    name="share_epg_source"
                    icon="Link"
                    title={translate.t(LABEL_SHARE)}
                    onclick={handle_share}
                />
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
    fn a_chosen_source_drops_the_own_settings() {
        let own = EpgSourceDto {
            url: "https://example.invalid/x.xml".into(),
            cache_duration: Some("1h".into()),
            priority: 2,
            ..EpgSourceDto::default()
        };
        assert_eq!(submitted_source(&own), Some(own.clone()));
        let link = EpgSourceDto { source: Some("guide".into()), priority: 2, ..EpgSourceDto::default() };
        assert_eq!(submitted_source(&EpgSourceDto { source: Some(" guide ".into()), ..own }), Some(link));
        assert_eq!(submitted_source(&EpgSourceDto::default()), None);
    }
}
