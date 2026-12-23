use crate::{
    app::components::{
        build_options, input::Input, select::Select, selection_first, BlockId, BlockInstance, Card, DropDownSelection,
        EditMode, SourceEditorContext, TextButton,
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
const LABEL_CACHE_DURATION: &str = "LABEL.CACHE_DURATION";
const LABEL_CHANNEL_ID: &str = "LABEL.EPG_CHANNEL_ID";
const LABEL_CHANNEL_TITLE: &str = "LABEL.EPG_CHANNEL_TITLE";
const LABEL_MATCH_NAMES: &str = "LABEL.EPG_MATCH_NAMES";
const LABEL_TIMEZONE: &str = "LABEL.TIMEZONE";

const TYPE_XMLTV: &str = "XMLTV";
const TYPE_ICS: &str = "ICS";

generate_form_reducer!(
    state: NamedEpgSourceFormState { form: NamedEpgSourceDto },
    action_name: NamedEpgSourceFormAction,
    fields {
        Name => name: String,
        SourceType => source_type: EpgSourceTypeDto,
        Url => url: String,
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
    if source.url.eq_ignore_ascii_case("auto") {
        return Err("MESSAGES.EPG_SOURCE_AUTO_REFUSED");
    }
    match source.source_type {
        // An XMLTV source with calendar settings is refused by the server.
        EpgSourceTypeDto::Xmltv => {
            source.channel_id = None;
            source.channel_title = None;
            source.match_names = Vec::new();
            source.ics = None;
        }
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
                form_state.dispatch(NamedEpgSourceFormAction::SourceType(source_type));
            })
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
                    html! { <Select name="epg_source_type" multi_select={false} on_select={on_type} options={types} /> }
                })}
                { edit_field_text!(form_state, translate.t(LABEL_URL), url, NamedEpgSourceFormAction::Url) }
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
                { config_field!(form, translate.t(LABEL_URL), url) }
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
        <div class="tp__source-editor-form tp__config-view-page">
            <div class="tp__source-editor-form__toolbar tp__form-page__toolbar">
                <TextButton class="secondary" name="cancel_epg_source_block" icon="Cancel"
                    title={translate.t("LABEL.CANCEL")} onclick={handle_cancel} />
                if props.allow_write {
                    <TextButton class="primary" name="apply_epg_source_block" icon="Accept"
                        title={translate.t("LABEL.OK")} onclick={handle_apply} />
                }
            </div>
            <div class="tp__source-editor-form__content">
                <div class="tp__source-editor-form__body">
                    <div class="tp__source-editor-form__body__pages">
                        { if props.allow_write { render_edit() } else { render_view() } }
                    </div>
                </div>
            </div>
        </div>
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
            "MESSAGES.EPG_SOURCE_AUTO_REFUSED"
        );
        assert_eq!(
            refused(NamedEpgSourceDto { source_type: EpgSourceTypeDto::Ics, ..free }),
            "MESSAGES.EPG_SOURCE_CHANNEL_ID_REQUIRED"
        );
    }
}
