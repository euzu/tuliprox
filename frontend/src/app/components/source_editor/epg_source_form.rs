use crate::{
    app::components::{
        input::Input, select::Select, selection_first, BlockId, BlockInstance, Card, DropDownOption, DropDownSelection,
        EditMode, EditorFormShell, EpgStrategyEditor, FilterInput, SourceEditorContext,
    },
    config_field, config_field_bool, config_field_child, config_field_optional, edit_field_bool, edit_field_list,
    edit_field_number_u16, edit_field_number_usize, edit_field_text, edit_field_text_option, generate_form_reducer,
    hooks::use_service_context,
    i18n::{use_translation, YewI18n},
    use_default_form_reducer,
};
use shared::model::{
    EpgSourceTypeDto, EpgStrategyDto, GeneratedEpgSourceDto, IcsEpgSourceConfigDto, NamedEpgSourceDto,
};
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
const LABEL_FILTER: &str = "LABEL.FILTER";
const LABEL_DAYS_PAST: &str = "LABEL.DAYS_PAST";
const LABEL_DAYS_FUTURE: &str = "LABEL.DAYS_FUTURE";
const LABEL_MAX_CHANNELS: &str = "LABEL.MAX_CHANNELS";
const LABEL_EPG_OVERRIDE: &str = "LABEL.EPG_OVERRIDE";
const LABEL_EPG_STRATEGIES: &str = "LABEL.EPG_STRATEGIES";
const LABEL_EPG_GENERATED: &str = "LABEL.EPG_GENERATED";

const TYPE_XMLTV: &str = "XMLTV";
const TYPE_ICS: &str = "ICS";
const TYPE_GENERATED: &str = "Generated";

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

generate_form_reducer!(
    state: GeneratedEpgFormState { form: GeneratedEpgSourceDto },
    action_name: GeneratedEpgFormAction,
    fields {
        Filter => filter: String,
        Timezone => timezone: String,
        DaysPast => days_past: u16,
        DaysFuture => days_future: u16,
        MaxChannels => max_channels: usize,
        OverrideEpg => override_epg: bool,
        Strategies => strategies: Vec<EpgStrategyDto>,
    }
);

fn type_label(source_type: EpgSourceTypeDto, translate: &YewI18n) -> String {
    match source_type {
        EpgSourceTypeDto::Xmltv => TYPE_XMLTV.to_string(),
        EpgSourceTypeDto::Ics => TYPE_ICS.to_string(),
        EpgSourceTypeDto::Generated => translate.t(LABEL_EPG_GENERATED),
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
    if source.source_type == EpgSourceTypeDto::Generated {
        source.url = String::new();
        source.input = None;
        source.cache_duration = None;
        source.channel_id = None;
        source.channel_title = None;
        source.match_names = Vec::new();
        source.ics = None;
        let mut generated = source.generated.take().unwrap_or_default();
        generated.filter = generated.filter.trim().to_string();
        generated.timezone = generated.timezone.trim().to_string();
        if generated.filter.is_empty() {
            return Err("MESSAGES.EPG_SOURCE_FILTER_REQUIRED");
        }
        if generated.strategies.is_empty() {
            return Err("MESSAGES.EPG_SOURCE_STRATEGY_REQUIRED");
        }
        source.generated = Some(generated);
        return Ok(source);
    }

    source.generated = None;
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
        EpgSourceTypeDto::Ics => {
            if source.channel_id.as_deref().is_none_or(|id| id.trim().is_empty()) {
                return Err("MESSAGES.EPG_SOURCE_CHANNEL_ID_REQUIRED");
            }
        }
        EpgSourceTypeDto::Generated => {}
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
        use_default_form_reducer!(NamedEpgSourceFormState { form: props.source.as_ref().clone() });
    let generated_state: UseReducerHandle<GeneratedEpgFormState> =
        use_default_form_reducer!(GeneratedEpgFormState { form: props.source.generated.clone().unwrap_or_default() });

    {
        let form_state = form_state.clone();
        let generated_state = generated_state.clone();
        use_effect_with(props.source.clone(), move |source| {
            form_state.dispatch(NamedEpgSourceFormAction::SetAll(source.as_ref().clone()));
            generated_state.dispatch(GeneratedEpgFormAction::SetAll(source.generated.clone().unwrap_or_default()));
        });
    }

    let handle_apply = {
        let source_editor_ctx = source_editor_ctx.clone();
        let form_state = form_state.clone();
        let generated_state = generated_state.clone();
        let translate = translate.clone();
        let block_id = props.block_id;
        Callback::from(move |_| {
            let mut candidate = form_state.form.clone();
            if candidate.source_type == EpgSourceTypeDto::Generated {
                candidate.generated = Some(generated_state.form.clone());
            }
            match checked_source(&candidate, &source_editor_ctx.other_epg_sources) {
                Ok(source) => {
                    source_editor_ctx.on_form_change.emit((block_id, BlockInstance::EpgSource(Rc::new(source))));
                    source_editor_ctx.edit_mode.set(EditMode::Inactive);
                }
                Err(key) => services.toastr.error(translate.t(key)),
            }
        })
    };
    let handle_cancel = {
        let source_editor_ctx = source_editor_ctx.clone();
        Callback::from(move |_| source_editor_ctx.edit_mode.set(EditMode::Inactive))
    };

    let form = &form_state.form;
    let is_ics = form.source_type == EpgSourceTypeDto::Ics;
    let is_generated = form.source_type == EpgSourceTypeDto::Generated;
    let account = form.input.clone().filter(|_| !is_ics && !is_generated);
    let timezone =
        form.ics.as_ref().map_or_else(|| IcsEpgSourceConfigDto::default().timezone, |ics| ics.timezone.clone());

    let render_edit = || {
        let on_type = {
            let form_state = form_state.clone();
            Callback::from(move |(_, selection): (String, DropDownSelection)| {
                let source_type = match selection_first(&selection) {
                    Some(TYPE_ICS) => EpgSourceTypeDto::Ics,
                    Some(TYPE_GENERATED) => EpgSourceTypeDto::Generated,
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
        let on_generated_filter = {
            let generated_state = generated_state.clone();
            Callback::from(move |new_filter: Option<String>| {
                generated_state.dispatch(GeneratedEpgFormAction::Filter(new_filter.unwrap_or_default()));
            })
        };
        let on_generated_strategies = {
            let generated_state = generated_state.clone();
            Callback::from(move |strategies: Vec<EpgStrategyDto>| {
                generated_state.dispatch(GeneratedEpgFormAction::Strategies(strategies));
            })
        };
        let types = Rc::new(vec![
            DropDownOption::new(TYPE_XMLTV, html! { TYPE_XMLTV }, form.source_type == EpgSourceTypeDto::Xmltv),
            DropDownOption::new(TYPE_ICS, html! { TYPE_ICS }, form.source_type == EpgSourceTypeDto::Ics),
            DropDownOption::new(
                TYPE_GENERATED,
                html! { translate.t(LABEL_EPG_GENERATED) },
                form.source_type == EpgSourceTypeDto::Generated,
            ),
        ]);
        html! {
            <Card class="tp__config-view__card">
                { edit_field_text!(form_state, translate.t(LABEL_NAME), name, NamedEpgSourceFormAction::Name) }
                { config_field_child!(translate.t(LABEL_TYPE), "NAMED_EPG_SOURCE.TYPE", {
                    html! { <Select name="epg_source_type" aria_label={Some(translate.t(LABEL_TYPE))} multi_select={false} on_select={on_type} options={types} /> }
                })}
                if !is_ics && !is_generated {
                    { config_field_child!(translate.t(LABEL_ACCOUNT), "NAMED_EPG_SOURCE.INPUT", {
                        html! { <Select name="epg_source_input" aria_label={Some(translate.t(LABEL_ACCOUNT))} multi_select={false} on_select={on_account} options={accounts} /> }
                    })}
                }
                if !is_generated && account.is_none() {
                    { edit_field_text!(form_state, translate.t(LABEL_URL), url, NamedEpgSourceFormAction::Url) }
                }
                if !is_generated {
                    { edit_field_text_option!(form_state, translate.t(LABEL_CACHE_DURATION), cache_duration, NamedEpgSourceFormAction::CacheDuration) }
                }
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
                if is_generated {
                    { config_field_child!(translate.t(LABEL_FILTER), "NAMED_EPG_SOURCE.FILTER", {
                        let filter_value = (!generated_state.form.filter.is_empty()).then(|| generated_state.form.filter.clone());
                        html! { <FilterInput filter={filter_value} on_change={on_generated_filter} /> }
                    })}
                    { edit_field_text!(generated_state, translate.t(LABEL_TIMEZONE), timezone, GeneratedEpgFormAction::Timezone, false, Some("NAMED_EPG_SOURCE.TIMEZONE".to_string())) }
                    { edit_field_number_u16!(generated_state, translate.t(LABEL_DAYS_PAST), days_past, GeneratedEpgFormAction::DaysPast, Some("NAMED_EPG_SOURCE.DAYS_PAST".to_string())) }
                    { edit_field_number_u16!(generated_state, translate.t(LABEL_DAYS_FUTURE), days_future, GeneratedEpgFormAction::DaysFuture, Some("NAMED_EPG_SOURCE.DAYS_FUTURE".to_string())) }
                    { edit_field_number_usize!(generated_state, translate.t(LABEL_MAX_CHANNELS), max_channels, GeneratedEpgFormAction::MaxChannels, Some("NAMED_EPG_SOURCE.MAX_CHANNELS".to_string())) }
                    { edit_field_bool!(generated_state, translate.t(LABEL_EPG_OVERRIDE), override_epg, GeneratedEpgFormAction::OverrideEpg, Some("NAMED_EPG_SOURCE.OVERRIDE".to_string())) }
                    { config_field_child!(translate.t(LABEL_EPG_STRATEGIES), "NAMED_EPG_SOURCE.STRATEGIES", {
                        html! {
                            <EpgStrategyEditor
                                strategies={Rc::new(generated_state.form.strategies.clone())}
                                readonly={false}
                                on_change={on_generated_strategies}
                            />
                        }
                    })}
                }
            </Card>
        }
    };
    let render_view = || {
        html! {
            <Card class="tp__config-view__card">
                { config_field!(form, translate.t(LABEL_NAME), name) }
                { config_field_child!(translate.t(LABEL_TYPE), "NAMED_EPG_SOURCE.TYPE", {
                    html! { <span class="tp__form-field__value">{type_label(form.source_type, &translate)}</span> }
                })}
                if !is_generated {
                    if let Some(account) = &account {
                        { config_field_child!(translate.t(LABEL_ACCOUNT), "NAMED_EPG_SOURCE.INPUT", {
                            html! { <span class="tp__form-field__value">{account.clone()}</span> }
                        })}
                    } else {
                        { config_field!(form, translate.t(LABEL_URL), url) }
                    }
                    { config_field_optional!(form, translate.t(LABEL_CACHE_DURATION), cache_duration) }
                }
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
                if is_generated {
                    { config_field_child!(translate.t(LABEL_FILTER), "NAMED_EPG_SOURCE.FILTER", {
                        html! { <span class="tp__form-field__value">{generated_state.form.filter.clone()}</span> }
                    })}
                    { config_field_child!(translate.t(LABEL_TIMEZONE), "NAMED_EPG_SOURCE.TIMEZONE", {
                        html! { <span class="tp__form-field__value">{generated_state.form.timezone.clone()}</span> }
                    })}
                    { config_field_child!(translate.t(LABEL_DAYS_PAST), "NAMED_EPG_SOURCE.DAYS_PAST", {
                        html! { <span class="tp__form-field__value">{generated_state.form.days_past.to_string()}</span> }
                    })}
                    { config_field_child!(translate.t(LABEL_DAYS_FUTURE), "NAMED_EPG_SOURCE.DAYS_FUTURE", {
                        html! { <span class="tp__form-field__value">{generated_state.form.days_future.to_string()}</span> }
                    })}
                    { config_field_child!(translate.t(LABEL_MAX_CHANNELS), "NAMED_EPG_SOURCE.MAX_CHANNELS", {
                        html! { <span class="tp__form-field__value">{generated_state.form.max_channels.to_string()}</span> }
                    })}
                    { config_field_bool!(generated_state.form, translate.t(LABEL_EPG_OVERRIDE), override_epg, Some("NAMED_EPG_SOURCE.OVERRIDE".to_string())) }
                    { config_field_child!(translate.t(LABEL_EPG_STRATEGIES), "NAMED_EPG_SOURCE.STRATEGIES", {
                        html! {
                            <EpgStrategyEditor
                                strategies={Rc::new(generated_state.form.strategies.clone())}
                                readonly={true}
                            />
                        }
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
    use shared::model::ChannelNameStrategyDto;

    fn source() -> NamedEpgSourceDto {
        NamedEpgSourceDto {
            name: " guide ".into(),
            url: " https://example.invalid/x.xml ".into(),
            ..Default::default()
        }
    }

    fn generated_source() -> NamedEpgSourceDto {
        NamedEpgSourceDto {
            name: " events ".into(),
            source_type: EpgSourceTypeDto::Generated,
            url: "https://example.invalid/ignored.xml".into(),
            input: Some("main".into()),
            cache_duration: Some("1h".into()),
            channel_id: Some("ch1".into()),
            channel_title: Some("Channel 1".into()),
            match_names: vec!["alias".into()],
            ics: Some(IcsEpgSourceConfigDto::default()),
            generated: Some(GeneratedEpgSourceDto {
                filter: r#" Group ~ "Sport" "#.into(),
                timezone: " UTC ".into(),
                strategies: vec![EpgStrategyDto::ChannelName(ChannelNameStrategyDto::default())],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_form_is_applied_trimmed_and_without_settings_of_the_other_type() {
        let form = NamedEpgSourceDto {
            channel_id: Some("f1".into()),
            ics: Some(Default::default()),
            generated: Some(GeneratedEpgSourceDto::default()),
            ..source()
        };
        let expected = NamedEpgSourceDto {
            name: "guide".into(),
            url: "https://example.invalid/x.xml".into(),
            ..Default::default()
        };
        assert_eq!(checked_source(&form, &["other".into()]), Ok(expected));
        let calendar = NamedEpgSourceDto { source_type: EpgSourceTypeDto::Ics, ..form };
        let checked_calendar = checked_source(&calendar, &[]).unwrap();
        assert_eq!(checked_calendar.channel_id.as_deref(), Some("f1"));
        assert_eq!(checked_calendar.generated, None);
    }

    #[test]
    fn a_generated_source_needs_no_url_and_clears_download_and_calendar_fields() {
        let checked = checked_source(&generated_source(), &[]).expect("valid generated source");
        assert_eq!(checked.name, "events");
        assert_eq!(checked.url, "");
        assert_eq!(checked.input, None);
        assert_eq!(checked.cache_duration, None);
        assert_eq!(checked.channel_id, None);
        assert_eq!(checked.channel_title, None);
        assert_eq!(checked.match_names, Vec::<String>::new());
        assert_eq!(checked.ics, None);
        let generated = checked.generated.expect("generated settings");
        assert_eq!(generated.filter, r#"Group ~ "Sport""#);
        assert_eq!(generated.timezone, "UTC");
    }

    #[test]
    fn a_generated_source_requires_filter_and_at_least_one_strategy() {
        let mut no_filter = generated_source();
        no_filter.generated.as_mut().unwrap().filter = "   ".into();
        assert_eq!(checked_source(&no_filter, &[]).unwrap_err(), "MESSAGES.EPG_SOURCE_FILTER_REQUIRED");

        let mut no_strategy = generated_source();
        no_strategy.generated.as_mut().unwrap().strategies.clear();
        assert_eq!(checked_source(&no_strategy, &[]).unwrap_err(), "MESSAGES.EPG_SOURCE_STRATEGY_REQUIRED");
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
