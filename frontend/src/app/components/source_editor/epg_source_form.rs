use crate::{
    app::components::{
        build_options, input::Input, select::Select, selection_first, BlockId, BlockInstance, Card, DropDownOption,
        DropDownSelection, EditMode, EditorFormShell, SourceEditorContext,
    },
    config_field, config_field_child, config_field_optional, edit_field_list, edit_field_text, edit_field_text_option,
    generate_form_reducer,
    hooks::use_service_context,
    i18n::use_translation,
};
use shared::model::{EpgSourceTypeDto, IcsEpgSourceConfigDto, NamedEpgSourceDto};
use std::rc::Rc;
use yew::{component, html, use_context, use_effect_with, use_reducer, Callback, Html, Properties, UseReducerHandle};

const LABEL_NAME: &str = "LABEL.NAME";
const LABEL_TYPE: &str = "LABEL.TYPE";
const LABEL_URL: &str = "LABEL.EPG_SOURCE_URL";
const LABEL_ACCOUNT: &str = "LABEL.EPG_SOURCE_INPUT";
const LABEL_OWN_URL: &str = "LABEL.EPG_SOURCE_OWN_URL";
const LABEL_CACHE_DURATION: &str = "LABEL.CACHE_DURATION";
const LABEL_CHANNEL_ID: &str = "LABEL.EPG_CHANNEL_ID";
const LABEL_CHANNEL_TITLE: &str = "LABEL.EPG_CHANNEL_TITLE";
const LABEL_MATCH_NAMES: &str = "LABEL.EPG_MATCH_NAMES";
const LABEL_TIMEZONE: &str = "LABEL.TIMEZONE";

const TYPE_XMLTV: &str = "XMLTV";
const TYPE_ICS: &str = "ICS";

const AUTO_URL: &str = "auto";

generate_form_reducer!(
    state: NamedEpgSourceFormState { form: NamedEpgSourceDto },
    action_name: NamedEpgSourceFormAction,
    fields {
        Name => name: String,
        SourceType => source_type: EpgSourceTypeDto,
        Url => url: String,
        Account => input: Option<String>,
        CacheDuration => cache_duration: Option<String>,
        ChannelId => channel_id: Option<String>,
        ChannelTitle => channel_title: Option<String>,
        MatchNames => match_names: Vec<String>,
        Ics => ics: Option<IcsEpgSourceConfigDto>,
    }
);

const fn type_name(source_type: EpgSourceTypeDto) -> &'static str {
    match source_type {
        EpgSourceTypeDto::Xmltv => TYPE_XMLTV,
        EpgSourceTypeDto::Ics => TYPE_ICS,
        EpgSourceTypeDto::Generated => "Generated",
    }
}

/// The source to store, or the message key of the reason why the form cannot be applied.
fn checked_source(form: &NamedEpgSourceDto, taken: &[String]) -> Result<NamedEpgSourceDto, &'static str> {
    let mut source = form.clone();
    source.name = source.name.trim().to_string();
    source.url = source.url.trim().to_string();
    if source.name.is_empty() {
        return Err("MESSAGES.EPG_SOURCE_NAME_REQUIRED");
    }
    if taken.contains(&source.name) {
        return Err("MESSAGES.EPG_SOURCE_NAME_TAKEN");
    }
    if source.url.is_empty() {
        return Err("MESSAGES.EPG_SOURCE_URL_REQUIRED");
    }
    let is_auto = source.url.eq_ignore_ascii_case(AUTO_URL);
    // A calendar has no account that could deliver it.
    if is_auto && source.source_type == EpgSourceTypeDto::Ics {
        return Err("MESSAGES.EPG_SOURCE_URL_REQUIRED");
    }
    if is_auto && source.input.is_none() {
        return Err("MESSAGES.EPG_SOURCE_INPUT_REQUIRED");
    }
    if !is_auto {
        source.input = None;
    }
    match source.source_type {
        // An XMLTV source with calendar settings is refused by the server.
        EpgSourceTypeDto::Xmltv => {
            source.channel_id = None;
            source.channel_title = None;
            source.match_names = Vec::new();
            source.ics = None;
        }
        // Configured in the source file, the editor has no fields for it yet.
        EpgSourceTypeDto::Generated => {}
        EpgSourceTypeDto::Ics => {
            if source.channel_id.as_deref().is_none_or(|id| id.trim().is_empty()) {
                return Err("MESSAGES.EPG_SOURCE_CHANNEL_ID_REQUIRED");
            }
        }
    }
    Ok(source)
}

#[derive(Properties, PartialEq, Clone)]
pub struct EpgSourceViewProps {
    pub(crate) block_id: BlockId,
    pub(crate) source: Rc<NamedEpgSourceDto>,
    #[prop_or(true)]
    pub(crate) allow_write: bool,
}

/// The form of an EPG source block.
#[component]
pub fn EpgSourceView(props: &EpgSourceViewProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let source_editor_ctx = use_context::<SourceEditorContext>().expect("SourceEditorContext not found");
    let form_state: UseReducerHandle<NamedEpgSourceFormState> =
        use_reducer(|| NamedEpgSourceFormState { form: props.source.as_ref().clone(), modified: false });

    {
        let form_state = form_state.clone();
        use_effect_with(props.source.clone(), move |source| {
            form_state.dispatch(NamedEpgSourceFormAction::SetAll(source.as_ref().clone()));
        });
    }

    let handle_apply = {
        let source_editor_ctx = source_editor_ctx.clone();
        let form_state = form_state.clone();
        let translate = translate.clone();
        let block_id = props.block_id;
        Callback::from(move |_| match checked_source(&form_state.form, &source_editor_ctx.other_epg_sources) {
            Ok(source) => {
                source_editor_ctx.on_form_change.emit((block_id, BlockInstance::EpgSource(Rc::new(source))));
                source_editor_ctx.edit_mode.set(EditMode::Inactive);
            }
            Err(key) => services.toastr.error(translate.t(key)),
        })
    };
    let handle_cancel = {
        let source_editor_ctx = source_editor_ctx.clone();
        Callback::from(move |_| source_editor_ctx.edit_mode.set(EditMode::Inactive))
    };

    let form = &form_state.form;
    let is_ics = form.source_type == EpgSourceTypeDto::Ics;
    let account = form.input.clone().filter(|_| !is_ics);
    let timezone =
        form.ics.as_ref().map_or_else(|| IcsEpgSourceConfigDto::default().timezone, |ics| ics.timezone.clone());

    let render_edit = || {
        let on_type = {
            let form_state = form_state.clone();
            Callback::from(move |(_, selection): (String, DropDownSelection)| {
                let source_type = match selection_first(&selection) {
                    Some(TYPE_ICS) => EpgSourceTypeDto::Ics,
                    _ => EpgSourceTypeDto::Xmltv,
                };
                if source_type == EpgSourceTypeDto::Ics && form_state.form.input.is_some() {
                    form_state.dispatch(NamedEpgSourceFormAction::Account(None));
                    form_state.dispatch(NamedEpgSourceFormAction::Url(String::new()));
                }
                form_state.dispatch(NamedEpgSourceFormAction::SourceType(source_type));
            })
        };
        let on_account = {
            let form_state = form_state.clone();
            Callback::from(move |(_, selection): (String, DropDownSelection)| {
                let account = selection_first(&selection).filter(|name| !name.is_empty()).map(ToString::to_string);
                // An account only works with `auto`. The address of an own URL starts empty.
                if account.is_some() {
                    form_state.dispatch(NamedEpgSourceFormAction::Url(AUTO_URL.to_string()));
                } else if form_state.form.input.is_some() {
                    form_state.dispatch(NamedEpgSourceFormAction::Url(String::new()));
                }
                form_state.dispatch(NamedEpgSourceFormAction::Account(account));
            })
        };
        let accounts = {
            let own = DropDownOption::new("", html! { translate.t(LABEL_OWN_URL) }, account.is_none());
            let names = &source_editor_ctx.epg_accounts;
            // An input that does not exist stays visible.
            let unknown = account.iter().filter(|name| !names.contains(name));
            let inputs = names.iter().chain(unknown);
            let inputs =
                inputs.map(|name| DropDownOption::new(name, html! { name.clone() }, account.as_ref() == Some(name)));
            Rc::new(std::iter::once(own).chain(inputs).collect::<Vec<_>>())
        };
        let on_timezone = {
            let form_state = form_state.clone();
            Callback::from(move |timezone: String| {
                let ics = IcsEpgSourceConfigDto { timezone, ..form_state.form.ics.clone().unwrap_or_default() };
                form_state.dispatch(NamedEpgSourceFormAction::Ics(Some(ics)));
            })
        };
        let types = Rc::new(build_options(
            [TYPE_XMLTV.to_string(), TYPE_ICS.to_string()],
            &type_name(form.source_type).to_string(),
            |value| html! { value.clone() },
        ));
        html! {
            <Card class="tp__config-view__card">
                { edit_field_text!(form_state, translate.t(LABEL_NAME), name, NamedEpgSourceFormAction::Name) }
                { config_field_child!(translate.t(LABEL_TYPE), "NAMED_EPG_SOURCE.TYPE", {
                    html! { <Select name="epg_source_type" aria_label={Some(translate.t(LABEL_TYPE))} multi_select={false} on_select={on_type} options={types} /> }
                })}
                if !is_ics {
                    { config_field_child!(translate.t(LABEL_ACCOUNT), "NAMED_EPG_SOURCE.INPUT", {
                        html! { <Select name="epg_source_input" aria_label={Some(translate.t(LABEL_ACCOUNT))} multi_select={false} on_select={on_account} options={accounts} /> }
                    })}
                }
                if account.is_none() {
                    { edit_field_text!(form_state, translate.t(LABEL_URL), url, NamedEpgSourceFormAction::Url) }
                }
                { edit_field_text_option!(form_state, translate.t(LABEL_CACHE_DURATION), cache_duration, NamedEpgSourceFormAction::CacheDuration) }
                if is_ics {
                    { edit_field_text_option!(form_state, translate.t(LABEL_CHANNEL_ID), channel_id, NamedEpgSourceFormAction::ChannelId) }
                    { edit_field_text_option!(form_state, translate.t(LABEL_CHANNEL_TITLE), channel_title, NamedEpgSourceFormAction::ChannelTitle) }
                    { edit_field_list!(form_state, translate.t(LABEL_MATCH_NAMES), match_names, NamedEpgSourceFormAction::MatchNames, translate.t(LABEL_MATCH_NAMES)) }
                    <div class="tp__form-field tp__form-field__text">
                        <Input
                            label={translate.t(LABEL_TIMEZONE)}
                            name="timezone"
                            field_id={Some("NAMED_EPG_SOURCE.TIMEZONE".to_string())}
                            value={timezone.clone()}
                            on_change={on_timezone}
                        />
                    </div>
                }
            </Card>
        }
    };
    let render_view = || {
        html! {
            <Card class="tp__config-view__card">
                { config_field!(form, translate.t(LABEL_NAME), name) }
                { config_field_child!(translate.t(LABEL_TYPE), "NAMED_EPG_SOURCE.TYPE", {
                    html! { <span class="tp__form-field__value">{type_name(form.source_type)}</span> }
                })}
                if let Some(account) = &account {
                    { config_field_child!(translate.t(LABEL_ACCOUNT), "NAMED_EPG_SOURCE.INPUT", {
                        html! { <span class="tp__form-field__value">{account.clone()}</span> }
                    })}
                } else {
                    { config_field!(form, translate.t(LABEL_URL), url) }
                }
                { config_field_optional!(form, translate.t(LABEL_CACHE_DURATION), cache_duration) }
                if is_ics {
                    { config_field_optional!(form, translate.t(LABEL_CHANNEL_ID), channel_id) }
                    { config_field_optional!(form, translate.t(LABEL_CHANNEL_TITLE), channel_title) }
                    { config_field_child!(translate.t(LABEL_MATCH_NAMES), "NAMED_EPG_SOURCE.MATCH_NAMES", {
                        html! { <span class="tp__form-field__value">{form.match_names.join(", ")}</span> }
                    })}
                    { config_field_child!(translate.t(LABEL_TIMEZONE), "NAMED_EPG_SOURCE.TIMEZONE", {
                        html! { <span class="tp__form-field__value">{timezone.clone()}</span> }
                    })}
                }
            </Card>
        }
    };

    html! {
        <EditorFormShell name="epg_source_block" allow_write={props.allow_write} on_cancel={handle_cancel} on_apply={handle_apply}>
            if props.allow_write { { render_edit() } } else { { render_view() } }
        </EditorFormShell>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> NamedEpgSourceDto {
        NamedEpgSourceDto {
            name: " guide ".into(),
            url: " https://example.invalid/x.xml ".into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_form_is_applied_trimmed_and_without_settings_of_the_other_type() {
        let form = NamedEpgSourceDto { channel_id: Some("f1".into()), ics: Some(Default::default()), ..source() };
        let expected = NamedEpgSourceDto {
            name: "guide".into(),
            url: "https://example.invalid/x.xml".into(),
            ..Default::default()
        };
        assert_eq!(checked_source(&form, &["other".into()]), Ok(expected));
        let calendar = NamedEpgSourceDto { source_type: EpgSourceTypeDto::Ics, ..form };
        assert_eq!(checked_source(&calendar, &[]).unwrap().channel_id.as_deref(), Some("f1"));
    }

    #[test]
    fn the_input_belongs_to_auto_only() {
        let form = NamedEpgSourceDto { url: "auto".into(), input: Some("main".into()), ..source() };
        let account = |form: &NamedEpgSourceDto| checked_source(form, &[]).unwrap().input;
        assert_eq!(account(&form).as_deref(), Some("main"));
        assert_eq!(account(&NamedEpgSourceDto { url: "/data/x.xml".into(), ..form.clone() }), None);
        let calendar = NamedEpgSourceDto { source_type: EpgSourceTypeDto::Ics, channel_id: Some("f1".into()), ..form };
        assert_eq!(checked_source(&calendar, &[]).unwrap_err(), "MESSAGES.EPG_SOURCE_URL_REQUIRED");
        assert_eq!(account(&NamedEpgSourceDto { url: "/data/f1.ics".into(), ..calendar }), None);
    }

    #[test]
    fn a_form_with_a_missing_or_used_value_is_refused() {
        let refused = |form: NamedEpgSourceDto| checked_source(&form, &["guide".into()]).unwrap_err();
        assert_eq!(refused(source()), "MESSAGES.EPG_SOURCE_NAME_TAKEN");
        assert_eq!(refused(NamedEpgSourceDto { name: " ".into(), ..source() }), "MESSAGES.EPG_SOURCE_NAME_REQUIRED");
        let free = NamedEpgSourceDto { name: "free".into(), ..source() };
        assert_eq!(
            refused(NamedEpgSourceDto { url: String::new(), ..free.clone() }),
            "MESSAGES.EPG_SOURCE_URL_REQUIRED"
        );
        assert_eq!(
            refused(NamedEpgSourceDto { url: "AUTO".into(), ..free.clone() }),
            "MESSAGES.EPG_SOURCE_INPUT_REQUIRED"
        );
        assert_eq!(
            refused(NamedEpgSourceDto { source_type: EpgSourceTypeDto::Ics, ..free }),
            "MESSAGES.EPG_SOURCE_CHANNEL_ID_REQUIRED"
        );
    }
}
