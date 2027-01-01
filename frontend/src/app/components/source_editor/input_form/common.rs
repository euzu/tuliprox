use super::{
    input_persist_hint_key, input_url_hint_key, ConfigInputFormAction, ConfigInputFormState,
    ConfigInputOptionsDtoFormState, ConfigInputOptionsFormAction, LABEL_ACCOUNT_DISABLED, LABEL_ALIAS_ACCOUNT_CHECK,
    LABEL_AUTO_LOWER_MAX_CONNECTIONS, LABEL_CACHE_DURATION, LABEL_CONTAINER_EXTENSION,
    LABEL_CONTAINER_EXTENSION_SAMPLING, LABEL_CONTAINER_EXTENSION_SAMPLING_MAX_CALLS,
    LABEL_CONTAINER_EXTENSION_SAMPLING_MIN_INTERVAL, LABEL_CONTAINER_EXTENSION_SAMPLING_STOP_AFTER_REFUSALS,
    LABEL_DISABLE_HLS_STREAMING, LABEL_ENABLED, LABEL_EXP_DATE, LABEL_FETCH_METHOD, LABEL_FLUSSONIC_HLS_AUDIO_TRACKS,
    LABEL_HEADERS, LABEL_LIVE, LABEL_LIVE_STREAMS, LABEL_MAX_CONNECTIONS, LABEL_METADATA, LABEL_NAME, LABEL_PASSWORD,
    LABEL_PERSIST, LABEL_PLAYBACK_PROVIDER, LABEL_PRIORITY, LABEL_PROBE, LABEL_PROBE_DELAY_SEC, LABEL_PROBE_FILTER,
    LABEL_PROBE_LIVE, LABEL_PROBE_LIVE_INTERVAL_HOURS, LABEL_PROBE_SERIES, LABEL_PROBE_VOD, LABEL_PROVIDER_ACCOUNT,
    LABEL_REDIRECT_SIGNING, LABEL_REDIRECT_SIGNING_AUD, LABEL_REDIRECT_SIGNING_BIND_CLIENT_IP,
    LABEL_REDIRECT_SIGNING_EXPIRES_PARAM, LABEL_REDIRECT_SIGNING_ISS, LABEL_REDIRECT_SIGNING_SCHEME,
    LABEL_REDIRECT_SIGNING_SECRET, LABEL_REDIRECT_SIGNING_SIGNATURE_PARAM, LABEL_REDIRECT_SIGNING_SUBJECT,
    LABEL_REDIRECT_SIGNING_TEMPLATE, LABEL_REDIRECT_SIGNING_TOKEN_PARAM, LABEL_REDIRECT_SIGNING_TTL_SECS,
    LABEL_RESOLVE, LABEL_RESOLVE_BACKGROUND, LABEL_RESOLVE_DELAY_SEC, LABEL_RESOLVE_FILTER, LABEL_RESOLVE_SERIES,
    LABEL_RESOLVE_TMDB, LABEL_RESOLVE_VOD, LABEL_SEQUENTIAL_GROUP, LABEL_SERIES, LABEL_SKIP, LABEL_UPDATE_QUALITY,
    LABEL_URL, LABEL_USERNAME, LABEL_USER_AGENT_STREAM_INDEX, LABEL_VOD, LABEL_XTREAM_LIVE_STREAM_USE_PREFIX,
    LABEL_XTREAM_LIVE_STREAM_WITHOUT_EXTENSION,
};
use crate::{
    app::components::{
        selection_parse_first, Card, DropDownOption, DropDownSelection, FilterInput, KeyValueEditor, RadioButtonGroup,
        RangeSlider, Select, TitledCard, ToolAction,
    },
    config_field, config_field_bool, config_field_child, config_field_optional, config_field_optional_hide,
    edit_field_bool, edit_field_exp_date, edit_field_number_i16, edit_field_number_option_u32,
    edit_field_number_option_u64, edit_field_number_u16, edit_field_number_u32, edit_field_text,
    edit_field_text_option, html_if,
    i18n::{use_translation, YewI18n},
    utils::content_cluster_presentation,
};
use shared::{
    model::{
        ConfigInputUpdateQualityDto, ContainerExtensionSamplingDto, FlussonicHlsCatchup, InputFetchMethod,
        RedirectSigningDto, RedirectSigningScheme, RedirectSigningSubject, XtreamCluster,
    },
    utils::BATCH_SCHEME_PREFIX,
};
use std::{collections::HashMap, rc::Rc};
use strum::IntoEnumIterator;
use yew::{classes, component, html, use_memo, Callback, Html, Properties, UseReducerHandle, UseStateHandle};

#[derive(Properties, Clone)]
pub(super) struct CommonInputFormProps {
    pub state: UseReducerHandle<ConfigInputFormState>,
    pub allow_write: bool,
    #[prop_or(true)]
    pub show_url: bool,
    #[prop_or(false)]
    pub simple_url: bool,
    #[prop_or(false)]
    pub credentials: bool,
    #[prop_or(false)]
    pub connection: bool,
    #[prop_or(false)]
    pub cache_duration: bool,
    #[prop_or(false)]
    pub staged_persist: bool,
    #[prop_or(true)]
    pub sequential_group: bool,
    #[prop_or_default]
    pub extra: Html,
    #[prop_or_default]
    pub lead: Html,
    #[prop_or_default]
    pub url_hint_key: Option<String>,
    #[prop_or_default]
    pub exp_date_tool_action: Option<ToolAction>,
}

impl PartialEq for CommonInputFormProps {
    fn eq(&self, _other: &Self) -> bool { false }
}

#[component]
pub(super) fn CommonInputForm(props: &CommonInputFormProps) -> Html {
    let translate = use_translation();
    let state = props.state.clone();
    let fetch_methods = use_memo((), |()| {
        [InputFetchMethod::GET, InputFetchMethod::POST].iter().map(ToString::to_string).collect::<Vec<_>>()
    });
    let method_selection = Rc::new(vec![state.form.method.to_string()]);
    let csv_batch = state.form.url.starts_with(BATCH_SCHEME_PREFIX);
    let credentials = props.credentials && !csv_batch;
    let connection = props.connection && !csv_batch;
    let url_hint = props.url_hint_key.clone().unwrap_or_else(|| input_url_hint_key(props.simple_url).to_string());

    if !props.allow_write {
        return html! {
            <Card class="tp__config-view__card">
                { config_field_bool!(state.form, translate.t(LABEL_ENABLED), enabled) }
                <div class={classes!(props.sequential_group.then_some("tp__config-view__cols-2"))}>
                    { config_field!(state.form, translate.t(LABEL_NAME), name) }
                    { html_if!(props.sequential_group, { config_field_optional!(state.form, translate.t(LABEL_SEQUENTIAL_GROUP), sequential_group) }) }
                </div>
                { props.lead.clone() }
                if props.show_url {
                    { config_field!(state.form, translate.t(LABEL_URL), url, Some(url_hint.clone())) }
                    { html_if!(credentials, {
                        <div class="tp__config-view__cols-2">
                            { config_field_optional!(state.form, translate.t(LABEL_USERNAME), username) }
                            { config_field_optional_hide!(state.form, translate.t(LABEL_PASSWORD), password) }
                        </div>
                    })}
                    { html_if!(connection, {
                        <>
                            <div class="tp__config-view__cols-2">
                                { config_field_child!(translate.t(LABEL_MAX_CONNECTIONS), "CONFIG_INPUT.MAX_CONNECTIONS", { html! { <span class="tp__form-field__value">{state.form.max_connections.to_string()}</span> } }) }
                                { config_field_child!(translate.t(LABEL_PRIORITY), "CONFIG_INPUT.PRIORITY", { html! { <span class="tp__form-field__value">{state.form.priority.to_string()}</span> } }) }
                            </div>
                            <div class="tp__config-view__cols-2">
                                { config_field_child!(translate.t(LABEL_EXP_DATE), "CONFIG_INPUT.EXP_DATE", { html! { <span class="tp__form-field__value">{state.form.exp_date.map_or_else(String::new, |value| value.to_string())}</span> } }) }
                                { html_if!(props.cache_duration, {
                                    { config_field_optional!(state.form, translate.t(LABEL_CACHE_DURATION), cache_duration) }
                                })}
                            </div>
                            { html_if!(state.form.account_disabled, {
                                <div class="tp__config-view__cols-2">
                                    { config_field_bool!(state.form, translate.t(LABEL_ACCOUNT_DISABLED), account_disabled) }
                                </div>
                            })}
                        </>
                    })}
                    { html_if!(!connection && props.cache_duration, {
                        { config_field_optional!(state.form, translate.t(LABEL_CACHE_DURATION), cache_duration) }
                    })}
                    <div class="tp__config-view__cols-2">
                        { config_field_child!(translate.t(LABEL_FETCH_METHOD), "INPUT_FORM.FETCH_METHOD", { html! { <span class="tp__form-field__value">{state.form.method.to_string()}</span> } }) }
                        { config_field_optional!(state.form, translate.t(LABEL_PERSIST), persist, Some(input_persist_hint_key(props.staged_persist).to_string())) }
                    </div>
                    { config_field_optional!(state.form, translate.t(LABEL_PLAYBACK_PROVIDER), playback_provider, Some("INPUT_FORM.PLAYBACK_PROVIDER".to_string())) }
                }
                {props.extra.clone()}
            </Card>
        };
    }

    html! {
        <Card class="tp__config-view__card">
            { edit_field_bool!(state, translate.t(LABEL_ENABLED), enabled, ConfigInputFormAction::Enabled) }
            <div class={classes!(props.sequential_group.then_some("tp__config-view__cols-2"))}>
                { edit_field_text!(state, translate.t(LABEL_NAME), name, ConfigInputFormAction::Name) }
                { html_if!(props.sequential_group, { edit_field_number_option_u32!(state, translate.t(LABEL_SEQUENTIAL_GROUP), sequential_group, ConfigInputFormAction::SequentialGroup) }) }
            </div>
            { props.lead.clone() }
            if props.show_url {
                { edit_field_text!(state, translate.t(LABEL_URL), url, ConfigInputFormAction::Url, false, Some(url_hint)) }
                { html_if!(credentials, {
                    <div class="tp__config-view__cols-2">
                        { edit_field_text_option!(state, translate.t(LABEL_USERNAME), username, ConfigInputFormAction::Username) }
                        { edit_field_text_option!(state, translate.t(LABEL_PASSWORD), password, ConfigInputFormAction::Password, true) }
                    </div>
                })}
                { html_if!(connection, {
                    <>
                        <div class="tp__config-view__cols-2">
                            { edit_field_bool!(state, translate.t(LABEL_ACCOUNT_DISABLED), account_disabled, ConfigInputFormAction::AccountDisabled) }
                        </div>
                        <div class="tp__config-view__cols-2">
                            { edit_field_number_u16!(state, translate.t(LABEL_MAX_CONNECTIONS), max_connections, ConfigInputFormAction::MaxConnections) }
                            { edit_field_number_i16!(state, translate.t(LABEL_PRIORITY), priority, ConfigInputFormAction::Priority) }
                        </div>
                        <div class="tp__config-view__cols-2">
                            { edit_field_exp_date!(state, translate.t(LABEL_EXP_DATE), exp_date, ConfigInputFormAction::ExpDate, props.exp_date_tool_action.clone()) }
                            { html_if!(props.cache_duration, {
                                { edit_field_text_option!(state, translate.t(LABEL_CACHE_DURATION), cache_duration, ConfigInputFormAction::CacheDuration) }
                            })}
                        </div>
                    </>
                })}
                { html_if!(!connection && props.cache_duration, {
                    { edit_field_text_option!(state, translate.t(LABEL_CACHE_DURATION), cache_duration, ConfigInputFormAction::CacheDuration) }
                })}
                <div class="tp__config-view__cols-2">
                    { config_field_child!(translate.t(LABEL_FETCH_METHOD), "INPUT_FORM.FETCH_METHOD", {
                        let state = state.clone();
                        html! {
                            <RadioButtonGroup multi_select={false} none_allowed={false}
                                on_select={Callback::from(move |selections: Rc<Vec<String>>| {
                                    if let Some(method) = selections.first().and_then(|value| value.parse().ok()) {
                                        state.dispatch(ConfigInputFormAction::Method(method));
                                    }
                                })}
                                options={fetch_methods.clone()} selected={method_selection} />
                        }
                    })}
                    <div class="tp__form-field tp__form-field__text">
                       { edit_field_text_option!(state, translate.t(LABEL_PERSIST), persist, ConfigInputFormAction::Persist, false, Some(input_persist_hint_key(props.staged_persist).to_string())) }
                    </div>
                </div>
                <div class="tp__form-field tp__form-field__text">
                    { edit_field_text_option!(state, translate.t(LABEL_PLAYBACK_PROVIDER), playback_provider, ConfigInputFormAction::PlaybackProvider, false, Some("INPUT_FORM.PLAYBACK_PROVIDER".to_string())) }
                </div>
            }
            {props.extra.clone()}
        </Card>
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) enum OptionsKind {
    Basic,
    M3u,
    Xtream,
    Stalker,
}

impl OptionsKind {
    pub(super) const fn supports_update_quality(self) -> bool { !matches!(self, Self::Basic) }

    pub(super) const fn supports_container_extension_sampling(self) -> bool { matches!(self, Self::Stalker) }

    pub(super) const fn supports_redirect_signing(self) -> bool { !matches!(self, Self::Basic) }
}

fn update_quality_value(update_quality: ConfigInputUpdateQualityDto, cluster: XtreamCluster) -> u8 {
    match cluster {
        XtreamCluster::Live => update_quality.live,
        XtreamCluster::Video => update_quality.vod,
        XtreamCluster::Series => update_quality.series,
    }
}

fn set_update_quality_value(update_quality: &mut ConfigInputUpdateQualityDto, cluster: XtreamCluster, value: u8) {
    match cluster {
        XtreamCluster::Live => update_quality.live = value,
        XtreamCluster::Video => update_quality.vod = value,
        XtreamCluster::Series => update_quality.series = value,
    }
}

const fn update_quality_field(cluster: XtreamCluster) -> (&'static str, &'static str) {
    let field = match cluster {
        XtreamCluster::Live => "update_quality_live",
        XtreamCluster::Video => "update_quality_vod",
        XtreamCluster::Series => "update_quality_series",
    };
    (field, content_cluster_presentation(cluster).label_key)
}

fn update_quality_content(
    quality: ConfigInputUpdateQualityDto,
    translate: impl Fn(&str) -> String,
    allow_write: bool,
    on_change: impl Fn(XtreamCluster) -> Callback<u8>,
) -> Html {
    let mut clusters = shared::model::xtream_const::XTREAM_CLUSTER;
    clusters.sort_by_key(|cluster| content_cluster_presentation(*cluster).rank);
    html! {
        <TitledCard title={translate(LABEL_UPDATE_QUALITY)}>
            {for clusters.into_iter().map(|cluster| {
                let (name, label) = update_quality_field(cluster);
                let value = update_quality_value(quality, cluster);
                let on_change = on_change(cluster);
                config_field_child!(translate(label), "INPUT_FORM.UPDATE_QUALITY", {
                    html! { <RangeSlider {name} {value} max={100} disabled={!allow_write} {on_change} /> }
                })
            })}
        </TitledCard>
    }
}

fn update_quality_options(
    state: &UseReducerHandle<ConfigInputOptionsDtoFormState>,
    translate: &YewI18n,
    allow_write: bool,
) -> Html {
    update_quality_content(
        state.form.update_quality,
        |key| translate.t(key),
        allow_write,
        |cluster| {
            if allow_write {
                let state = state.clone();
                Callback::from(move |value| {
                    let mut update_quality = state.form.update_quality;
                    set_update_quality_value(&mut update_quality, cluster, value);
                    state.dispatch(ConfigInputOptionsFormAction::UpdateQuality(update_quality));
                })
            } else {
                Callback::noop()
            }
        },
    )
}

/// The opt-in sampling block inside the container-extension card.
///
/// Sampling spends portal requests, so the limits sit beside the toggle that enables them: an operator
/// who turns it on sees the call budget, the pause between calls and the refusal limit in one place.
fn container_extension_sampling_options(
    state: &UseReducerHandle<ConfigInputOptionsDtoFormState>,
    translate: &YewI18n,
    allow_write: bool,
) -> Html {
    let sampling = state.form.container_extension_sampling;

    let enabled = if allow_write {
        let state = state.clone();
        html! {
            <crate::app::components::ToggleSwitch
                value={sampling.enabled}
                readonly={false}
                on_change={Callback::from(move |enabled| {
                    let mut sampling = state.form.container_extension_sampling;
                    sampling.enabled = enabled;
                    state.dispatch(ConfigInputOptionsFormAction::ContainerExtensionSampling(sampling));
                })} />
        }
    } else {
        html! { <crate::app::components::ToggleSwitch value={sampling.enabled} readonly={true} /> }
    };

    html! { <>
        { config_field_child!(translate.t(LABEL_CONTAINER_EXTENSION_SAMPLING), "container_extension_sampling", "/EXPLANATION/CONFIG_INPUT_OPTIONS/CONTAINER_EXTENSION_SAMPLING", {
            html! { <>{enabled}</> }
        }) }
        <div class="tp__config-view__cols-2">
            { sampling_number_field(state, translate, allow_write, LABEL_CONTAINER_EXTENSION_SAMPLING_MAX_CALLS, "container_extension_sampling_max_calls", sampling.max_calls_per_update, |sampling, value| sampling.max_calls_per_update = value) }
            { sampling_number_field(state, translate, allow_write, LABEL_CONTAINER_EXTENSION_SAMPLING_MIN_INTERVAL, "container_extension_sampling_min_interval", sampling.min_interval_secs, |sampling, value| sampling.min_interval_secs = value) }
        </div>
        { sampling_number_field(state, translate, allow_write, LABEL_CONTAINER_EXTENSION_SAMPLING_STOP_AFTER_REFUSALS, "container_extension_sampling_stop_after_refusals", u16::from(sampling.stop_after_refusals), |sampling, value| sampling.stop_after_refusals = u8::try_from(value).unwrap_or(u8::MAX)) }
    </> }
}

/// One numeric sampling limit. Editable writes the whole block back through one action, because the
/// limits live in a nested option block rather than beside the other input options.
fn sampling_number_field(
    state: &UseReducerHandle<ConfigInputOptionsDtoFormState>,
    translate: &YewI18n,
    allow_write: bool,
    label: &str,
    name: &'static str,
    value: u16,
    set: impl Fn(&mut ContainerExtensionSamplingDto, u16) + 'static,
) -> Html {
    if allow_write {
        let state = state.clone();
        html! {
            <div class="tp__form-field tp__form-field__number">
                <crate::app::components::number_input::NumberInput
                    label={translate.t(label)}
                    name={name}
                    field_id={Some(crate::app::components::dto_field_id(&state.form, name))}
                    value={i64::from(value)}
                    on_change={Callback::from(move |value: Option<i64>| {
                        let value = value.and_then(|value| u16::try_from(value).ok()).unwrap_or(0);
                        let mut sampling = state.form.container_extension_sampling;
                        set(&mut sampling, value);
                        state.dispatch(ConfigInputOptionsFormAction::ContainerExtensionSampling(sampling));
                    })}
                />
            </div>
        }
    } else {
        html! {
            <div class="tp__form-field tp__form-field__number">
                <crate::app::components::FieldLabel label={translate.t(label)} field_id={name.to_string()} />
                <span class="tp__form-field__value">{value.to_string()}</span>
            </div>
        }
    }
}

/// One text field of the signing block. Editable writes the whole block back through one action,
/// because the fields live in a nested option block rather than beside the other input options.
#[allow(clippy::too_many_arguments)]
fn signing_text_field(
    state: &UseReducerHandle<ConfigInputOptionsDtoFormState>,
    translate: &YewI18n,
    allow_write: bool,
    label: &str,
    name: &'static str,
    value: String,
    hidden: bool,
    set: impl Fn(&mut RedirectSigningDto, String) + 'static,
) -> Html {
    if allow_write {
        let state = state.clone();
        html! {
            <div class="tp__form-field tp__form-field__text">
                <crate::app::components::input::Input
                    label={translate.t(label)}
                    hidden={hidden}
                    name={name}
                    field_id={Some(crate::app::components::dto_field_id(&state.form, name))}
                    value={value}
                    on_change={Callback::from(move |value: String| {
                        if let Some(mut signing) = state.form.redirect_signing.clone() {
                            set(&mut signing, value);
                            state.dispatch(ConfigInputOptionsFormAction::RedirectSigning(Some(signing)));
                        }
                    })}
                />
            </div>
        }
    } else if hidden {
        html! {
            <div class="tp__form-field tp__form-field__text">
                <crate::app::components::FieldLabel label={translate.t(label)} field_id={name.to_string()} />
                <span class="tp__form-field__value">
                    <crate::app::components::HideContent content={value}></crate::app::components::HideContent>
                </span>
            </div>
        }
    } else {
        html! {
            <div class="tp__form-field tp__form-field__text">
                <crate::app::components::FieldLabel label={translate.t(label)} field_id={name.to_string()} />
                <span class="tp__form-field__value">{value}</span>
            </div>
        }
    }
}

fn signing_scheme_options(selected: RedirectSigningScheme) -> Rc<Vec<DropDownOption>> {
    Rc::new(
        RedirectSigningScheme::iter()
            .map(|value| {
                let id = value.to_string();
                DropDownOption::new(&id, html! { &id }, value == selected)
            })
            .collect(),
    )
}

fn signing_subject_options(selected: RedirectSigningSubject) -> Rc<Vec<DropDownOption>> {
    Rc::new(
        [(RedirectSigningSubject::Opaque, "opaque"), (RedirectSigningSubject::Username, "username")]
            .into_iter()
            .map(|(value, id)| DropDownOption::new(id, html! { id }, value == selected))
            .collect(),
    )
}

/// The signed-redirect block. Enabling it creates the block with defaults; the secret stays an
/// `${env:VAR}` reference or a file path and a literal value travels masked through the API.
fn redirect_signing_options(
    state: &UseReducerHandle<ConfigInputOptionsDtoFormState>,
    translate: &YewI18n,
    allow_write: bool,
) -> Html {
    let signing = state.form.redirect_signing.clone();
    let enabled = if allow_write {
        let state_toggle = state.clone();
        html! {
            <crate::app::components::ToggleSwitch
                value={signing.is_some()}
                readonly={false}
                on_change={Callback::from(move |enabled: bool| {
                    let next = enabled.then_some(RedirectSigningDto::default());
                    state_toggle.dispatch(ConfigInputOptionsFormAction::RedirectSigning(next));
                })} />
        }
    } else {
        html! { <crate::app::components::ToggleSwitch value={signing.is_some()} readonly={true} /> }
    };
    let toggle = config_field_child!(
        translate.t(LABEL_REDIRECT_SIGNING),
        "redirect_signing",
        "/EXPLANATION/CONFIG_INPUT_OPTIONS/REDIRECT_SIGNING",
        {
            html! { <>{enabled}</> }
        }
    );
    let Some(signing) = signing else {
        return toggle;
    };

    let scheme = if allow_write {
        let options = signing_scheme_options(signing.scheme);
        let state_scheme = state.clone();
        config_field_child!(translate.t(LABEL_REDIRECT_SIGNING_SCHEME), "redirect_signing_scheme", {
            html! { <Select name="redirect_signing_scheme" aria_label={Some(translate.t(LABEL_REDIRECT_SIGNING_SCHEME))} multi_select={false} required={true} {options}
            on_select={Callback::from(move |(_, selection): (String, DropDownSelection)| {
                if let Some(value) = selection_parse_first::<RedirectSigningScheme>(&selection) {
                    if let Some(mut signing) = state_scheme.form.redirect_signing.clone() {
                        signing.scheme = value;
                        state_scheme.dispatch(ConfigInputOptionsFormAction::RedirectSigning(Some(signing)));
                    }
                }
            })} /> }
        })
    } else {
        config_field_child!(translate.t(LABEL_REDIRECT_SIGNING_SCHEME), "redirect_signing_scheme", {
            html! { <span class="tp__form-field__value">{signing.scheme.to_string()}</span> }
        })
    };

    let ttl = if allow_write {
        let state_ttl = state.clone();
        html! {
            <div class="tp__form-field tp__form-field__number">
                <crate::app::components::number_input::NumberInput
                    label={translate.t(LABEL_REDIRECT_SIGNING_TTL_SECS)}
                    name="redirect_signing_ttl_secs"
                    field_id={Some(crate::app::components::dto_field_id(&state.form, "redirect_signing_ttl_secs"))}
                    value={i64::try_from(signing.ttl_secs).unwrap_or(i64::MAX)}
                    min_i64={Some(0)}
                    on_change={Callback::from(move |value: Option<i64>| {
                        let ttl = value.and_then(|value| u64::try_from(value).ok());
                        if let (Some(ttl), Some(mut signing)) = (ttl, state_ttl.form.redirect_signing.clone()) {
                            signing.ttl_secs = ttl;
                            state_ttl.dispatch(ConfigInputOptionsFormAction::RedirectSigning(Some(signing)));
                        }
                    })}
                />
            </div>
        }
    } else {
        html! {
            <div class="tp__form-field tp__form-field__number">
                <crate::app::components::FieldLabel label={translate.t(LABEL_REDIRECT_SIGNING_TTL_SECS)} field_id={"redirect_signing_ttl_secs".to_string()} />
                <span class="tp__form-field__value">{signing.ttl_secs.to_string()}</span>
            </div>
        }
    };

    let subject = if allow_write {
        let options = signing_subject_options(signing.subject);
        let state_subject = state.clone();
        config_field_child!(translate.t(LABEL_REDIRECT_SIGNING_SUBJECT), "redirect_signing_subject", {
            html! { <Select name="redirect_signing_subject" aria_label={Some(translate.t(LABEL_REDIRECT_SIGNING_SUBJECT))} multi_select={false} required={true} {options}
            on_select={Callback::from(move |(_, selection): (String, DropDownSelection)| {
                let value = selection_parse_first::<String>(&selection);
                let subject = match value.as_deref() {
                    Some("username") => Some(RedirectSigningSubject::Username),
                    Some("opaque") => Some(RedirectSigningSubject::Opaque),
                    _ => None,
                };
                if let (Some(subject), Some(mut signing)) = (subject, state_subject.form.redirect_signing.clone()) {
                    signing.subject = subject;
                    state_subject.dispatch(ConfigInputOptionsFormAction::RedirectSigning(Some(signing)));
                }
            })} /> }
        })
    } else {
        let subject_label = match signing.subject {
            RedirectSigningSubject::Opaque => "opaque",
            RedirectSigningSubject::Username => "username",
        };
        config_field_child!(translate.t(LABEL_REDIRECT_SIGNING_SUBJECT), "redirect_signing_subject", {
            html! { <span class="tp__form-field__value">{subject_label}</span> }
        })
    };

    let bind_toggle = if allow_write {
        let state_bind = state.clone();
        html! {
            <crate::app::components::ToggleSwitch
                value={signing.bind_client_ip}
                readonly={false}
                on_change={Callback::from(move |enabled| {
                    if let Some(mut signing) = state_bind.form.redirect_signing.clone() {
                        signing.bind_client_ip = enabled;
                        state_bind.dispatch(ConfigInputOptionsFormAction::RedirectSigning(Some(signing)));
                    }
                })} />
        }
    } else {
        html! { <crate::app::components::ToggleSwitch value={signing.bind_client_ip} readonly={true} /> }
    };

    html! { <>
        {toggle}
        {scheme}
        { signing_text_field(state, translate, allow_write, LABEL_REDIRECT_SIGNING_SECRET, "redirect_signing_secret", signing.secret.clone(), true, |signing, value| signing.secret = value) }
        <div class="tp__config-view__cols-2">
            {ttl}
            {subject}
        </div>
        <div class="tp__config-view__cols-2">
            { signing_text_field(state, translate, allow_write, LABEL_REDIRECT_SIGNING_TOKEN_PARAM, "redirect_signing_token_param", signing.token_param.clone().unwrap_or_default(), false, |signing, value| { signing.token_param = (!value.trim().is_empty()).then_some(value); }) }
            { signing_text_field(state, translate, allow_write, LABEL_REDIRECT_SIGNING_EXPIRES_PARAM, "redirect_signing_expires_param", signing.expires_param.clone().unwrap_or_default(), false, |signing, value| { signing.expires_param = (!value.trim().is_empty()).then_some(value); }) }
        </div>
        <div class="tp__config-view__cols-2">
            { signing_text_field(state, translate, allow_write, LABEL_REDIRECT_SIGNING_SIGNATURE_PARAM, "redirect_signing_signature_param", signing.signature_param.clone().unwrap_or_default(), false, |signing, value| { signing.signature_param = (!value.trim().is_empty()).then_some(value); }) }
            { signing_text_field(state, translate, allow_write, LABEL_REDIRECT_SIGNING_TEMPLATE, "redirect_signing_template", signing.template.clone().unwrap_or_default(), false, |signing, value| { signing.template = (!value.trim().is_empty()).then_some(value); }) }
        </div>
        <div class="tp__config-view__cols-2">
            { signing_text_field(state, translate, allow_write, LABEL_REDIRECT_SIGNING_AUD, "redirect_signing_aud", signing.aud.clone().unwrap_or_default(), false, |signing, value| { signing.aud = (!value.trim().is_empty()).then_some(value); }) }
            { signing_text_field(state, translate, allow_write, LABEL_REDIRECT_SIGNING_ISS, "redirect_signing_iss", signing.iss.clone().unwrap_or_default(), false, |signing, value| { signing.iss = (!value.trim().is_empty()).then_some(value); }) }
        </div>
        { config_field_child!(translate.t(LABEL_REDIRECT_SIGNING_BIND_CLIENT_IP), "redirect_signing_bind_client_ip", {
            html! { <>{bind_toggle}</> }
        }) }
    </> }
}

fn flussonic_hls_catchup_options(selected: FlussonicHlsCatchup) -> Rc<Vec<DropDownOption>> {
    Rc::new(
        FlussonicHlsCatchup::iter()
            .map(|value| {
                let id = value.to_string();
                DropDownOption::new(&id, html! { &id }, value == selected)
            })
            .collect(),
    )
}

fn m3u_options(
    state: &UseReducerHandle<ConfigInputOptionsDtoFormState>,
    translate: &YewI18n,
    allow_write: bool,
    update_quality: Html,
) -> Html {
    let label = translate.t("LABEL.FLUSSONIC_HLS_CATCHUP");
    let catchup = if allow_write {
        let options = flussonic_hls_catchup_options(state.form.flussonic_hls_catchup);
        let state = state.clone();
        config_field_child!(label, "CONFIG_INPUT_OPTIONS.FLUSSONIC_HLS_CATCHUP", {
            html! { <Select name="flussonic_hls_catchup" aria_label={Some(label.clone())} multi_select={false} required={true} {options}
            on_select={Callback::from(move |(_, selection): (String, DropDownSelection)| {
                if let Some(value) = selection_parse_first::<FlussonicHlsCatchup>(&selection) {
                    state.dispatch(ConfigInputOptionsFormAction::FlussonicHlsCatchup(value));
                }
            })} /> }
        })
    } else {
        config_field_child!(label, "CONFIG_INPUT_OPTIONS.FLUSSONIC_HLS_CATCHUP", {
            html! { <span class="tp__form-field__value">{state.form.flussonic_hls_catchup.to_string()}</span> }
        })
    };
    let window_label = translate.t("LABEL.FLUSSONIC_HLS_CATCHUP_MAX_DURATION_SECS");
    let window = if allow_write {
        edit_field_number_u32!(
            state,
            window_label,
            flussonic_hls_catchup_max_duration_secs,
            ConfigInputOptionsFormAction::FlussonicHlsCatchupMaxDurationSecs
        )
    } else {
        config_field_child!(window_label, "CONFIG_INPUT_OPTIONS.FLUSSONIC_HLS_CATCHUP_MAX_DURATION_SECS", {
            html! { <span class="tp__form-field__value">{state.form.flussonic_hls_catchup_max_duration_secs.to_string()}</span> }
        })
    };
    html! {
        <>
            <TitledCard title={translate.t(LABEL_LIVE_STREAMS)}>{catchup}{window}</TitledCard>
            {update_quality}
        </>
    }
}

#[derive(Properties, Clone)]
pub(super) struct InputOptionsFormProps {
    pub state: UseReducerHandle<ConfigInputOptionsDtoFormState>,
    pub headers: UseStateHandle<HashMap<String, String>>,
    pub allow_write: bool,
    pub kind: OptionsKind,
    #[prop_or_default]
    pub extra: Html,
}

impl PartialEq for InputOptionsFormProps {
    fn eq(&self, _other: &Self) -> bool { false }
}

#[component]
pub(super) fn InputOptionsForm(props: &InputOptionsFormProps) -> Html {
    let translate = use_translation();
    let state = props.state.clone();
    let headers = props.headers.clone();
    let update_quality = if props.kind.supports_update_quality() {
        update_quality_options(&state, &translate, props.allow_write)
    } else {
        Html::default()
    };
    let type_options = match (props.allow_write, props.kind) {
        (_, OptionsKind::Basic) => Html::default(),
        (_, OptionsKind::M3u) => m3u_options(&state, &translate, props.allow_write, update_quality),
        (false, OptionsKind::Stalker) => html! {
            <>
            <TitledCard title={translate.t("LABEL.SKIP")}>
                <div class="tp__config-view__cols-3">
                    { config_field_bool!(state.form, translate.t(LABEL_LIVE), skip_live) }
                    { config_field_bool!(state.form, translate.t(LABEL_VOD), skip_vod) }
                    { config_field_bool!(state.form, translate.t(LABEL_SERIES), skip_series) }
                </div>
            </TitledCard>
            {update_quality}
            <TitledCard title={translate.t("LABEL.STALKER")}>
                { config_field_bool!(state.form, translate.t("LABEL.STALKER_BULK_EPG"), stalker_bulk_epg) }
                {props.extra.clone()}
            </TitledCard>
            </>
        },
        (true, OptionsKind::Stalker) => html! {
            <>
            <TitledCard title={translate.t("LABEL.SKIP")}>
                <div class="tp__config-view__cols-3">
                    { edit_field_bool!(state, translate.t(LABEL_LIVE), skip_live, ConfigInputOptionsFormAction::SkipLive) }
                    { edit_field_bool!(state, translate.t(LABEL_VOD), skip_vod, ConfigInputOptionsFormAction::SkipVod) }
                    { edit_field_bool!(state, translate.t(LABEL_SERIES), skip_series, ConfigInputOptionsFormAction::SkipSeries) }
                </div>
            </TitledCard>
            {update_quality}
            <TitledCard title={translate.t("LABEL.STALKER")}>
                { edit_field_bool!(state, translate.t("LABEL.STALKER_BULK_EPG"), stalker_bulk_epg, ConfigInputOptionsFormAction::StalkerBulkEpg) }
                {props.extra.clone()}
            </TitledCard>
            </>
        },
        (false, OptionsKind::Xtream) => xtream_options_readonly(&state, &translate, update_quality),
        (true, OptionsKind::Xtream) => xtream_options_editable(&state, &translate, update_quality),
    };
    html! {
        <Card class="tp__config-view__card">
            {type_options}
            <TitledCard title={translate.t(LABEL_CONTAINER_EXTENSION)}>
                if props.allow_write {
                    { edit_field_text_option!(state, translate.t(LABEL_CONTAINER_EXTENSION), default_container_extension, ConfigInputOptionsFormAction::DefaultContainerExtension, false, "/EXPLANATION/CONFIG_INPUT_OPTIONS/DEFAULT_CONTAINER_EXTENSION") }
                } else {
                    { config_field_optional!(state.form, translate.t(LABEL_CONTAINER_EXTENSION), default_container_extension) }
                }
                if props.kind.supports_container_extension_sampling() {
                    { container_extension_sampling_options(&state, &translate, props.allow_write) }
                }
            </TitledCard>
            if props.kind.supports_redirect_signing() {
                <TitledCard title={translate.t(LABEL_REDIRECT_SIGNING)}>
                    { redirect_signing_options(&state, &translate, props.allow_write) }
                </TitledCard>
            }
            <TitledCard title={translate.t("LABEL.SHARE_LIVE_STREAMS")}>
                if props.allow_write {
                    { edit_field_number_option_u64!(state, translate.t("LABEL.SHARED_BURST_SECS"), shared_burst_secs, ConfigInputOptionsFormAction::SharedBurstSecs) }
                } else {
                    { config_field_child!(translate.t("LABEL.SHARED_BURST_SECS"), "CONFIG_INPUT_OPTIONS.SHARED_BURST_SECS", {
                        html! { <span class="tp__form-field__value">{state.form.shared_burst_secs.map(|secs| secs.to_string()).unwrap_or_default()}</span> }
                    }) }
                }
            </TitledCard>
            <TitledCard title={translate.t(LABEL_METADATA)}>
                if props.allow_write {
                    { edit_field_bool!(state, translate.t(LABEL_RESOLVE_TMDB), resolve_tmdb, ConfigInputOptionsFormAction::ResolveTmdb) }
                } else {
                    { config_field_bool!(state.form, translate.t(LABEL_RESOLVE_TMDB), resolve_tmdb) }
                }
            </TitledCard>
            { config_field_child!(translate.t(LABEL_HEADERS), "INPUT_FORM.HEADERS", {
                let headers = headers.clone();
                html! { <>
                    if props.allow_write {
                        { edit_field_bool!(state, translate.t(LABEL_USER_AGENT_STREAM_INDEX), user_agent_stream_index, ConfigInputOptionsFormAction::UserAgentStreamIndex) }
                    } else {
                        { config_field_bool!(state.form, translate.t(LABEL_USER_AGENT_STREAM_INDEX), user_agent_stream_index) }
                    }
                    if props.allow_write {
                        { edit_field_bool!(state, translate.t(LABEL_FLUSSONIC_HLS_AUDIO_TRACKS), flussonic_hls_audio_tracks, ConfigInputOptionsFormAction::FlussonicHlsAudioTracks) }
                    } else {
                        { config_field_bool!(state.form, translate.t(LABEL_FLUSSONIC_HLS_AUDIO_TRACKS), flussonic_hls_audio_tracks) }
                    }
                    <KeyValueEditor entries={(*headers).clone()} readonly={!props.allow_write}
                        key_placeholder={translate.t("LABEL.HEADER_NAME")} value_placeholder={translate.t("LABEL.HEADER_VALUE")}
                        on_change={Callback::from(move |value| headers.set(value))} />
                </> }
            })}
        </Card>
    }
}

fn xtream_options_readonly(
    state: &UseReducerHandle<ConfigInputOptionsDtoFormState>,
    translate: &YewI18n,
    update_quality: Html,
) -> Html {
    html! { <>
        <TitledCard title={translate.t(LABEL_SKIP)}><div class="tp__config-view__cols-3">
            { config_field_bool!(state.form, translate.t(LABEL_LIVE), skip_live) }
            { config_field_bool!(state.form, translate.t(LABEL_VOD), skip_vod) }
            { config_field_bool!(state.form, translate.t(LABEL_SERIES), skip_series) }
        </div></TitledCard>
        {update_quality}
        <TitledCard title={translate.t(LABEL_LIVE_STREAMS)}><div class="tp__config-view__cols-2">
            { config_field_bool!(state.form, translate.t(LABEL_XTREAM_LIVE_STREAM_USE_PREFIX), xtream_live_stream_use_prefix) }
            { config_field_bool!(state.form, translate.t(LABEL_XTREAM_LIVE_STREAM_WITHOUT_EXTENSION), xtream_live_stream_without_extension) }
            { config_field_bool!(state.form, translate.t(LABEL_DISABLE_HLS_STREAMING), disable_hls_streaming) }
        </div></TitledCard>
        <TitledCard title={translate.t(LABEL_PROVIDER_ACCOUNT)}><div class="tp__config-view__cols-2">
            { config_field_bool!(state.form, translate.t(LABEL_ALIAS_ACCOUNT_CHECK), alias_account_check) }
            { config_field_bool!(state.form, translate.t(LABEL_AUTO_LOWER_MAX_CONNECTIONS), auto_lower_max_connections) }
        </div></TitledCard>
        <TitledCard title={translate.t(LABEL_RESOLVE)}>
            <div class="tp__config-view__cols-2">
                { config_field_bool!(state.form, translate.t(LABEL_RESOLVE_VOD), resolve_vod) }
                { config_field_bool!(state.form, translate.t(LABEL_RESOLVE_SERIES), resolve_series) }
            </div>
            { config_field_child!(translate.t(LABEL_RESOLVE_DELAY_SEC), "CONFIG_INPUT_OPTIONS.RESOLVE_DELAY", { html! { <span class="tp__form-field__value">{state.form.resolve_delay.to_string()}</span> } }) }
            { config_field_bool!(state.form, translate.t(LABEL_RESOLVE_BACKGROUND), resolve_background) }
            { config_field_optional!(state.form, translate.t(LABEL_RESOLVE_FILTER), resolve_filter) }
        </TitledCard>
        <TitledCard title={translate.t(LABEL_PROBE)}>
            <div class="tp__config-view__cols-2">
                { config_field_bool!(state.form, translate.t(LABEL_PROBE_LIVE), probe_live) }
                { config_field_bool!(state.form, translate.t(LABEL_PROBE_VOD), probe_vod) }
            </div>
            <div class="tp__config-view__cols-2">
                { config_field_bool!(state.form, translate.t(LABEL_PROBE_SERIES), probe_series) }
            </div>
            <div class="tp__config-view__cols-2">
                { config_field_child!(translate.t(LABEL_PROBE_DELAY_SEC), "CONFIG_INPUT_OPTIONS.PROBE_DELAY", { html! { <span class="tp__form-field__value">{state.form.probe_delay.to_string()}</span> } }) }
                { config_field_child!(translate.t(LABEL_PROBE_LIVE_INTERVAL_HOURS), "CONFIG_INPUT_OPTIONS.PROBE_LIVE_INTERVAL_HOURS", { html! { <span class="tp__form-field__value">{state.form.probe_live_interval_hours.to_string()}</span> } }) }
            </div>
            { config_field_optional!(state.form, translate.t(LABEL_PROBE_FILTER), probe_filter) }
        </TitledCard>
    </> }
}

fn xtream_options_editable(
    state: &UseReducerHandle<ConfigInputOptionsDtoFormState>,
    translate: &YewI18n,
    update_quality: Html,
) -> Html {
    html! { <>
        <TitledCard title={translate.t(LABEL_SKIP)}><div class="tp__config-view__cols-3">
            { edit_field_bool!(state, translate.t(LABEL_LIVE), skip_live, ConfigInputOptionsFormAction::SkipLive) }
            { edit_field_bool!(state, translate.t(LABEL_VOD), skip_vod, ConfigInputOptionsFormAction::SkipVod) }
            { edit_field_bool!(state, translate.t(LABEL_SERIES), skip_series, ConfigInputOptionsFormAction::SkipSeries) }
        </div></TitledCard>
        {update_quality}
        <TitledCard title={translate.t(LABEL_LIVE_STREAMS)}><div class="tp__config-view__cols-2">
            { edit_field_bool!(state, translate.t(LABEL_XTREAM_LIVE_STREAM_USE_PREFIX), xtream_live_stream_use_prefix, ConfigInputOptionsFormAction::XtreamLiveStreamUsePrefix) }
            { edit_field_bool!(state, translate.t(LABEL_XTREAM_LIVE_STREAM_WITHOUT_EXTENSION), xtream_live_stream_without_extension, ConfigInputOptionsFormAction::XtreamLiveStreamWithoutExtension) }
            { edit_field_bool!(state, translate.t(LABEL_DISABLE_HLS_STREAMING), disable_hls_streaming, ConfigInputOptionsFormAction::DisableHlsStreaming) }
        </div></TitledCard>
        <TitledCard title={translate.t(LABEL_PROVIDER_ACCOUNT)}><div class="tp__config-view__cols-2">
            { edit_field_bool!(state, translate.t(LABEL_ALIAS_ACCOUNT_CHECK), alias_account_check, ConfigInputOptionsFormAction::AliasAccountCheck) }
            { edit_field_bool!(state, translate.t(LABEL_AUTO_LOWER_MAX_CONNECTIONS), auto_lower_max_connections, ConfigInputOptionsFormAction::AutoLowerMaxConnections) }
        </div></TitledCard>
        <TitledCard title={translate.t(LABEL_RESOLVE)}>
            <div class="tp__config-view__cols-2">
                { edit_field_bool!(state, translate.t(LABEL_RESOLVE_VOD), resolve_vod, ConfigInputOptionsFormAction::ResolveVod) }
                { edit_field_bool!(state, translate.t(LABEL_RESOLVE_SERIES), resolve_series, ConfigInputOptionsFormAction::ResolveSeries) }
            </div>
            { edit_field_number_u16!(state, translate.t(LABEL_RESOLVE_DELAY_SEC), resolve_delay, ConfigInputOptionsFormAction::ResolveDelay) }
            { edit_field_bool!(state, translate.t(LABEL_RESOLVE_BACKGROUND), resolve_background, ConfigInputOptionsFormAction::ResolveBackground) }
            { config_field_child!(translate.t(LABEL_RESOLVE_FILTER), "CONFIG_INPUT_OPTIONS.RESOLVE_FILTER", {
                let state = state.clone();
                html! { <FilterInput filter={state.form.resolve_filter.clone().unwrap_or_default()} on_change={Callback::from(move |value| state.dispatch(ConfigInputOptionsFormAction::ResolveFilter(value)))} /> }
            })}
        </TitledCard>
        <TitledCard title={translate.t(LABEL_PROBE)}>
            <div class="tp__config-view__cols-2">
                { edit_field_bool!(state, translate.t(LABEL_PROBE_LIVE), probe_live, ConfigInputOptionsFormAction::ProbeLive) }
                { edit_field_bool!(state, translate.t(LABEL_PROBE_VOD), probe_vod, ConfigInputOptionsFormAction::ProbeVod) }
            </div>
            <div class="tp__config-view__cols-2">
                { edit_field_bool!(state, translate.t(LABEL_PROBE_SERIES), probe_series, ConfigInputOptionsFormAction::ProbeSeries) }
            </div>
            <div class="tp__config-view__cols-2">
                { edit_field_number_u16!(state, translate.t(LABEL_PROBE_DELAY_SEC), probe_delay, ConfigInputOptionsFormAction::ProbeDelay) }
                { edit_field_number_u32!(state, translate.t(LABEL_PROBE_LIVE_INTERVAL_HOURS), probe_live_interval_hours, ConfigInputOptionsFormAction::ProbeLiveIntervalHours) }
            </div>
            { config_field_child!(translate.t(LABEL_PROBE_FILTER), "CONFIG_INPUT_OPTIONS.PROBE_FILTER", {
                let state = state.clone();
                html! { <FilterInput filter={state.form.probe_filter.clone().unwrap_or_default()} on_change={Callback::from(move |value| state.dispatch(ConfigInputOptionsFormAction::ProbeFilter(value)))} /> }
            })}
        </TitledCard>
    </> }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flussonic_catchup_select_exposes_only_supported_values_and_selects_loaded_mode(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for selected in [FlussonicHlsCatchup::Native, FlussonicHlsCatchup::BoundedArchive] {
            let options = flussonic_hls_catchup_options(selected);
            let ids: Vec<_> = options.iter().map(|option| option.id.as_str()).collect();
            assert_eq!(ids, ["native", "bounded_archive"]);
            let active: Vec<_> = options.iter().filter(|option| option.selected).collect();
            assert_eq!(active.len(), 1);
            assert_eq!(active[0].id.parse::<FlussonicHlsCatchup>()?, selected);
            for option in options.iter() {
                let mode = option.id.parse::<FlussonicHlsCatchup>()?;
                assert_eq!(serde_json::to_value(mode)?, serde_json::json!(option.id));
            }
        }
        assert!("other".parse::<FlussonicHlsCatchup>().is_err());
        for source in [
            include_str!("../../../../../public/assets/i18n/en.json"),
            include_str!("../../../../../public/assets/i18n/ru.json"),
            include_str!("../../../../../public/assets/i18n/ar.json"),
        ] {
            let translations: serde_json::Value = serde_json::from_str(source)?;
            for key in [
                "/LABEL/FLUSSONIC_HLS_CATCHUP",
                "/EXPLANATION/CONFIG_INPUT_OPTIONS/FLUSSONIC_HLS_CATCHUP",
                "/LABEL/FLUSSONIC_HLS_CATCHUP_MAX_DURATION_SECS",
                "/EXPLANATION/CONFIG_INPUT_OPTIONS/FLUSSONIC_HLS_CATCHUP_MAX_DURATION_SECS",
            ] {
                assert!(translations
                    .pointer(key)
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|text| !text.is_empty()));
            }
        }
        Ok(())
    }

    #[test]
    fn update_quality_slider_uses_content_taxonomy_without_renaming_config_fields() {
        let translations: serde_json::Value =
            serde_json::from_str(include_str!("../../../../../public/assets/i18n/en.json")).unwrap();
        let translate = |key: &str| {
            translations
                .pointer(&format!("/{}", key.replace('.', "/")))
                .and_then(serde_json::Value::as_str)
                .unwrap()
                .to_owned()
        };
        let quality = ConfigInputUpdateQualityDto { live: 11, vod: 22, series: 33 };
        let callback = Callback::noop();
        for allow_write in [false, true] {
            let actual = update_quality_content(quality, translate, allow_write, |_| callback.clone());
            // Compare the complete production VNode, including FieldLabel and RangeSlider
            // properties, in exact order. No source-text or set/contains assertion.
            let expected = html! {
                <TitledCard title={translate(LABEL_UPDATE_QUALITY)}>
                    {for [("Live", "update_quality_live", 11u8), ("Series", "update_quality_series", 33u8), ("Movies", "update_quality_vod", 22u8)].into_iter().map(|(label, name, value)| {
                        config_field_child!(label, "INPUT_FORM.UPDATE_QUALITY", {
                            html! { <RangeSlider {name} {value} max={100} disabled={!allow_write} on_change={callback.clone()} /> }
                        })
                    })}
                </TitledCard>
            };
            assert_eq!(actual, expected, "visible labels/order, values, field names and readonly state");
        }
        let mut changed = quality;
        set_update_quality_value(&mut changed, XtreamCluster::Series, 94);
        assert_eq!(serde_json::to_value(changed).unwrap(), serde_json::json!({"live": 11, "vod": 22, "series": 94}));
        assert_eq!(update_quality_value(changed, XtreamCluster::Video), 22);
    }
}
