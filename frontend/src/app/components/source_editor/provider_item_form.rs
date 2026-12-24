use crate::{
    app::components::{
        select::Select, selection_first, selection_vec, Card, DropDownOption, DropDownSelection, Tag, TagList,
        TextButton,
    },
    config_field, config_field_bool, config_field_child, edit_field_bool, edit_field_number_u64, edit_field_text,
    generate_form_reducer,
    i18n::use_translation,
};
use shared::{
    model::{
        ConfigProviderDto, DnsPrefer, DnsScheme, OnConnectErrorPolicy, OnResolveErrorPolicy, ProviderDnsDto,
        ProviderUrlSelectionPolicy,
    },
    utils::Internable,
};
use std::{collections::HashSet, rc::Rc, sync::Arc};
use yew::{component, html, use_effect_with, use_reducer, use_state, Callback, Html, Properties, UseReducerHandle};

const LABEL_PROVIDER_NAME: &str = "LABEL.PROVIDER_NAME";
const LABEL_PROVIDER_URLS: &str = "LABEL.PROVIDER_URLS";
const LABEL_PROVIDER_URL_SELECTION_POLICY: &str = "LABEL.PROVIDER_URL_SELECTION_POLICY";
const LABEL_ADD_URL: &str = "LABEL.ADD_URL";
const LABEL_PROVIDER_DNS: &str = "LABEL.PROVIDER_DNS";
const LABEL_DNS_ENABLED: &str = "LABEL.DNS_ENABLED";
const LABEL_DNS_REFRESH_SECS: &str = "LABEL.DNS_REFRESH_SECS";
const LABEL_DNS_PREFER: &str = "LABEL.DNS_PREFER";
const LABEL_DNS_MAX_ADDRS: &str = "LABEL.DNS_MAX_ADDRS";
const LABEL_DNS_SCHEMES: &str = "LABEL.DNS_SCHEMES";
const LABEL_DNS_KEEP_VHOST: &str = "LABEL.DNS_KEEP_VHOST";
const LABEL_DNS_ON_RESOLVE_ERROR: &str = "LABEL.DNS_ON_RESOLVE_ERROR";
const LABEL_DNS_ON_CONNECT_ERROR: &str = "LABEL.DNS_ON_CONNECT_ERROR";
const LABEL_DNS_PREFER_SYSTEM: &str = "LABEL.DNS_PREFER_SYSTEM";
const LABEL_DNS_PREFER_IPV4: &str = "LABEL.DNS_PREFER_IPV4";
const LABEL_DNS_PREFER_IPV6: &str = "LABEL.DNS_PREFER_IPV6";
const LABEL_DNS_SCHEME_HTTP: &str = "LABEL.DNS_SCHEME_HTTP";
const LABEL_DNS_SCHEME_HTTPS: &str = "LABEL.DNS_SCHEME_HTTPS";
const LABEL_DNS_RESOLVE_KEEP_LAST_GOOD: &str = "LABEL.DNS_RESOLVE_KEEP_LAST_GOOD";
const LABEL_DNS_RESOLVE_FALLBACK_TO_HOSTNAME: &str = "LABEL.DNS_RESOLVE_FALLBACK_TO_HOSTNAME";
const LABEL_DNS_CONNECT_TRY_NEXT_IP: &str = "LABEL.DNS_CONNECT_TRY_NEXT_IP";
const LABEL_DNS_CONNECT_ROTATE_PROVIDER_URL: &str = "LABEL.DNS_CONNECT_ROTATE_PROVIDER_URL";
const LABEL_PROVIDER_URL_SELECTION_RESUME_LAST_WORKING: &str = "LABEL.PROVIDER_URL_SELECTION_RESUME_LAST_WORKING";
const LABEL_PROVIDER_URL_SELECTION_RESTART_FROM_FIRST: &str = "LABEL.PROVIDER_URL_SELECTION_RESTART_FROM_FIRST";
const VALIDATION_PROVIDER_REQUIRED: &str = "Provider name and at least one URL are required.";

const DNS_PREFER_IPV4: &str = "ipv4";
const DNS_PREFER_IPV6: &str = "ipv6";
const DNS_PREFER_SYSTEM: &str = "system";
const DNS_SCHEME_HTTP: &str = "http";
const DNS_SCHEME_HTTPS: &str = "https";
const DNS_RESOLVE_KEEP_LAST_GOOD: &str = "keep_last_good";
const DNS_RESOLVE_FALLBACK_TO_HOSTNAME: &str = "fallback_to_hostname";
const DNS_CONNECT_TRY_NEXT_IP: &str = "try_next_ip";
const DNS_CONNECT_ROTATE_PROVIDER_URL: &str = "rotate_provider_url";
const PROVIDER_URL_SELECTION_RESUME_LAST_WORKING: &str = "resume_last_working";
const PROVIDER_URL_SELECTION_RESTART_FROM_FIRST: &str = "restart_from_first";

generate_form_reducer!(
    state: ProviderFormState { form: ConfigProviderDto },
    action_name: ProviderFormAction,
    fields {
        Name => name: Arc<str>,
        ProviderUrlSelectionPolicy => provider_url_selection_policy: ProviderUrlSelectionPolicy,
    }
);

generate_form_reducer!(
    state: ProviderDnsFormState { form: ProviderDnsDto },
    action_name: ProviderDnsFormAction,
    fields {
        Enabled => enabled: bool,
        RefreshSecs => refresh_secs: u64,
        Prefer => prefer: DnsPrefer,
        MaxAddrs => max_addrs: Option<usize>,
        Schemes => schemes: Option<Vec<DnsScheme>>,
        KeepVhost => keep_vhost: bool,
        OnResolveError => on_resolve_error: OnResolveErrorPolicy,
        OnConnectError => on_connect_error: OnConnectErrorPolicy,
    }
);

fn dns_prefer_to_id(prefer: DnsPrefer) -> &'static str {
    match prefer {
        DnsPrefer::Ipv4 => DNS_PREFER_IPV4,
        DnsPrefer::Ipv6 => DNS_PREFER_IPV6,
        DnsPrefer::System => DNS_PREFER_SYSTEM,
    }
}

fn dns_prefer_from_id(id: &str) -> DnsPrefer {
    match id {
        DNS_PREFER_IPV4 => DnsPrefer::Ipv4,
        DNS_PREFER_IPV6 => DnsPrefer::Ipv6,
        _ => DnsPrefer::System,
    }
}

fn on_resolve_error_to_id(policy: OnResolveErrorPolicy) -> &'static str {
    match policy {
        OnResolveErrorPolicy::KeepLastGood => DNS_RESOLVE_KEEP_LAST_GOOD,
        OnResolveErrorPolicy::FallbackToHostname => DNS_RESOLVE_FALLBACK_TO_HOSTNAME,
    }
}

fn on_resolve_error_from_id(id: &str) -> OnResolveErrorPolicy {
    match id {
        DNS_RESOLVE_FALLBACK_TO_HOSTNAME => OnResolveErrorPolicy::FallbackToHostname,
        _ => OnResolveErrorPolicy::KeepLastGood,
    }
}

fn on_connect_error_to_id(policy: OnConnectErrorPolicy) -> &'static str {
    match policy {
        OnConnectErrorPolicy::TryNextIp => DNS_CONNECT_TRY_NEXT_IP,
        OnConnectErrorPolicy::RotateProviderUrl => DNS_CONNECT_ROTATE_PROVIDER_URL,
    }
}

fn on_connect_error_from_id(id: &str) -> OnConnectErrorPolicy {
    match id {
        DNS_CONNECT_ROTATE_PROVIDER_URL => OnConnectErrorPolicy::RotateProviderUrl,
        _ => OnConnectErrorPolicy::TryNextIp,
    }
}

fn provider_url_selection_policy_to_id(policy: ProviderUrlSelectionPolicy) -> &'static str {
    match policy {
        ProviderUrlSelectionPolicy::ResumeLastWorking => PROVIDER_URL_SELECTION_RESUME_LAST_WORKING,
        ProviderUrlSelectionPolicy::RestartFromFirst => PROVIDER_URL_SELECTION_RESTART_FROM_FIRST,
    }
}

fn provider_url_selection_policy_from_id(id: &str) -> ProviderUrlSelectionPolicy {
    match id {
        PROVIDER_URL_SELECTION_RESTART_FROM_FIRST => ProviderUrlSelectionPolicy::RestartFromFirst,
        _ => ProviderUrlSelectionPolicy::ResumeLastWorking,
    }
}

fn provider_url_selection_policy_label_key(policy: ProviderUrlSelectionPolicy) -> &'static str {
    match policy {
        ProviderUrlSelectionPolicy::ResumeLastWorking => LABEL_PROVIDER_URL_SELECTION_RESUME_LAST_WORKING,
        ProviderUrlSelectionPolicy::RestartFromFirst => LABEL_PROVIDER_URL_SELECTION_RESTART_FROM_FIRST,
    }
}

fn scheme_to_id(scheme: DnsScheme) -> &'static str {
    match scheme {
        DnsScheme::Http => DNS_SCHEME_HTTP,
        DnsScheme::Https => DNS_SCHEME_HTTPS,
    }
}

fn schemes_from_ids(ids: Vec<String>) -> Option<Vec<DnsScheme>> {
    let selected = ids.into_iter().collect::<HashSet<_>>();
    let mut schemes = Vec::new();
    if selected.contains(DNS_SCHEME_HTTP) {
        schemes.push(DnsScheme::Http);
    }
    if selected.contains(DNS_SCHEME_HTTPS) {
        schemes.push(DnsScheme::Https);
    }
    if schemes.is_empty() {
        None
    } else {
        Some(schemes)
    }
}

fn has_meaningful_dns_config(dns: &ProviderDnsDto) -> bool {
    dns.enabled
        || dns.refresh_secs != ProviderDnsDto::default().refresh_secs
        || dns.prefer != DnsPrefer::default()
        || dns.max_addrs.is_some()
        || dns.schemes.as_ref().is_some_and(|schemes| !schemes.is_empty())
        || dns.keep_vhost
        || dns.overrides.as_ref().is_some_and(|overrides| !overrides.is_empty())
        || dns.on_resolve_error != OnResolveErrorPolicy::default()
        || dns.on_connect_error != OnConnectErrorPolicy::default()
}

#[derive(Properties, PartialEq, Clone)]
pub struct ProviderItemFormProps {
    pub on_submit: Callback<ConfigProviderDto>,
    pub on_cancel: Callback<()>,
    #[prop_or_default]
    pub initial: Option<ConfigProviderDto>,
    #[prop_or(false)]
    pub readonly: bool,
}

#[component]
pub fn ProviderItemForm(props: &ProviderItemFormProps) -> Html {
    let translate = use_translation();

    let initial = props.initial.clone().unwrap_or_else(|| ConfigProviderDto {
        name: "".intern(),
        urls: Vec::new(),
        provider_url_selection_policy: ProviderUrlSelectionPolicy::default(),
        dns: None,
    });

    let form_state: UseReducerHandle<ProviderFormState> =
        use_reducer(|| ProviderFormState { form: initial.clone(), modified: false });
    let dns_state: UseReducerHandle<ProviderDnsFormState> =
        use_reducer(|| ProviderDnsFormState { form: initial.dns.clone().unwrap_or_default(), modified: false });

    let urls_state = use_state(|| {
        initial.urls.iter().map(|u| Rc::new(Tag { label: u.to_string(), class: None })).collect::<Vec<_>>()
    });
    let validation_error = use_state(|| None::<String>);

    {
        let form_state = form_state.clone();
        let dns_state = dns_state.clone();
        let urls_state = urls_state.clone();
        let validation_error = validation_error.clone();
        use_effect_with(props.initial.clone(), move |initial| {
            let initial = initial.clone().unwrap_or_else(|| ConfigProviderDto {
                name: "".intern(),
                urls: Vec::new(),
                provider_url_selection_policy: ProviderUrlSelectionPolicy::default(),
                dns: None,
            });
            form_state.dispatch(ProviderFormAction::SetAll(initial.clone()));
            dns_state.dispatch(ProviderDnsFormAction::SetAll(initial.dns.clone().unwrap_or_default()));
            urls_state.set(
                initial.urls.iter().map(|u| Rc::new(Tag { label: u.to_string(), class: None })).collect::<Vec<_>>(),
            );
            validation_error.set(None);
            || ()
        });
    }

    let handle_urls_change = {
        let urls_state = urls_state.clone();
        let validation_error = validation_error.clone();
        Callback::from(move |tags: Vec<Rc<Tag>>| {
            urls_state.set(tags);
            validation_error.set(None);
        })
    };

    let handle_submit = {
        let form_state = form_state.clone();
        let dns_state = dns_state.clone();
        let urls_state = urls_state.clone();
        let validation_error = validation_error.clone();
        let on_submit = props.on_submit.clone();
        Callback::from(move |_| {
            let mut data = form_state.form.clone();
            data.name = data.name.trim().to_string().intern();
            data.urls = (*urls_state)
                .iter()
                .map(|t| t.label.trim().to_string().intern())
                .filter(|u: &Arc<str>| !u.is_empty())
                .collect();
            let dns_form = dns_state.form.clone();
            data.dns = if has_meaningful_dns_config(&dns_form) { Some(dns_form) } else { None };
            if data.name.is_empty() || data.urls.is_empty() {
                validation_error.set(Some(VALIDATION_PROVIDER_REQUIRED.to_string()));
                return;
            }
            validation_error.set(None);
            on_submit.emit(data);
        })
    };

    let handle_cancel = {
        let on_cancel = props.on_cancel.clone();
        Callback::from(move |_| {
            on_cancel.emit(());
        })
    };

    let form_valid =
        !form_state.form.name.trim().is_empty() && (*urls_state).iter().any(|tag| !tag.label.trim().is_empty());

    let dns_prefer_options = Rc::new(vec![
        DropDownOption::new(
            DNS_PREFER_SYSTEM,
            html! { { translate.t(LABEL_DNS_PREFER_SYSTEM) } },
            dns_prefer_to_id(dns_state.form.prefer) == DNS_PREFER_SYSTEM,
        ),
        DropDownOption::new(
            DNS_PREFER_IPV4,
            html! { { translate.t(LABEL_DNS_PREFER_IPV4) } },
            dns_prefer_to_id(dns_state.form.prefer) == DNS_PREFER_IPV4,
        ),
        DropDownOption::new(
            DNS_PREFER_IPV6,
            html! { { translate.t(LABEL_DNS_PREFER_IPV6) } },
            dns_prefer_to_id(dns_state.form.prefer) == DNS_PREFER_IPV6,
        ),
    ]);
    let dns_prefer_state = dns_state.clone();
    let handle_dns_prefer_select = Callback::from(move |(_, selection): (String, DropDownSelection)| {
        let prefer = selection_first(&selection).map_or(DnsPrefer::default(), dns_prefer_from_id);
        dns_prefer_state.dispatch(ProviderDnsFormAction::Prefer(prefer));
    });

    let selected_dns_schemes = dns_state
        .form
        .schemes
        .as_ref()
        .map_or_else(HashSet::new, |schemes| schemes.iter().copied().map(scheme_to_id).collect::<HashSet<_>>());
    let dns_scheme_options = Rc::new(vec![
        DropDownOption::new(
            DNS_SCHEME_HTTP,
            html! { { translate.t(LABEL_DNS_SCHEME_HTTP) } },
            selected_dns_schemes.contains(DNS_SCHEME_HTTP),
        ),
        DropDownOption::new(
            DNS_SCHEME_HTTPS,
            html! { { translate.t(LABEL_DNS_SCHEME_HTTPS) } },
            selected_dns_schemes.contains(DNS_SCHEME_HTTPS),
        ),
    ]);
    let dns_schemes_state = dns_state.clone();
    let handle_dns_schemes_select = Callback::from(move |(_, selection): (String, DropDownSelection)| {
        let schemes = schemes_from_ids(selection_vec(selection));
        dns_schemes_state.dispatch(ProviderDnsFormAction::Schemes(schemes));
    });

    let dns_on_resolve_error_options = Rc::new(vec![
        DropDownOption::new(
            DNS_RESOLVE_KEEP_LAST_GOOD,
            html! { { translate.t(LABEL_DNS_RESOLVE_KEEP_LAST_GOOD) } },
            on_resolve_error_to_id(dns_state.form.on_resolve_error) == DNS_RESOLVE_KEEP_LAST_GOOD,
        ),
        DropDownOption::new(
            DNS_RESOLVE_FALLBACK_TO_HOSTNAME,
            html! { { translate.t(LABEL_DNS_RESOLVE_FALLBACK_TO_HOSTNAME) } },
            on_resolve_error_to_id(dns_state.form.on_resolve_error) == DNS_RESOLVE_FALLBACK_TO_HOSTNAME,
        ),
    ]);
    let dns_on_resolve_error_state = dns_state.clone();
    let handle_dns_on_resolve_error_select = Callback::from(move |(_, selection): (String, DropDownSelection)| {
        let policy = selection_first(&selection).map_or(OnResolveErrorPolicy::default(), on_resolve_error_from_id);
        dns_on_resolve_error_state.dispatch(ProviderDnsFormAction::OnResolveError(policy));
    });

    let dns_on_connect_error_options = Rc::new(vec![
        DropDownOption::new(
            DNS_CONNECT_TRY_NEXT_IP,
            html! { { translate.t(LABEL_DNS_CONNECT_TRY_NEXT_IP) } },
            on_connect_error_to_id(dns_state.form.on_connect_error) == DNS_CONNECT_TRY_NEXT_IP,
        ),
        DropDownOption::new(
            DNS_CONNECT_ROTATE_PROVIDER_URL,
            html! { { translate.t(LABEL_DNS_CONNECT_ROTATE_PROVIDER_URL) } },
            on_connect_error_to_id(dns_state.form.on_connect_error) == DNS_CONNECT_ROTATE_PROVIDER_URL,
        ),
    ]);
    let dns_on_connect_error_state = dns_state.clone();
    let handle_dns_on_connect_error_select = Callback::from(move |(_, selection): (String, DropDownSelection)| {
        let policy = selection_first(&selection).map_or(OnConnectErrorPolicy::default(), on_connect_error_from_id);
        dns_on_connect_error_state.dispatch(ProviderDnsFormAction::OnConnectError(policy));
    });

    let provider_url_selection_policy_options = Rc::new(vec![
        DropDownOption::new(
            PROVIDER_URL_SELECTION_RESUME_LAST_WORKING,
            html! { { translate.t(LABEL_PROVIDER_URL_SELECTION_RESUME_LAST_WORKING) } },
            provider_url_selection_policy_to_id(form_state.form.provider_url_selection_policy)
                == PROVIDER_URL_SELECTION_RESUME_LAST_WORKING,
        ),
        DropDownOption::new(
            PROVIDER_URL_SELECTION_RESTART_FROM_FIRST,
            html! { { translate.t(LABEL_PROVIDER_URL_SELECTION_RESTART_FROM_FIRST) } },
            provider_url_selection_policy_to_id(form_state.form.provider_url_selection_policy)
                == PROVIDER_URL_SELECTION_RESTART_FROM_FIRST,
        ),
    ]);
    let provider_policy_state = form_state.clone();
    let handle_provider_policy_select = Callback::from(move |(_, selection): (String, DropDownSelection)| {
        let policy = selection_first(&selection)
            .map_or(ProviderUrlSelectionPolicy::default(), provider_url_selection_policy_from_id);
        provider_policy_state.dispatch(ProviderFormAction::ProviderUrlSelectionPolicy(policy));
    });

    html! {
        <Card class="tp__config-view__card tp__item-form">
            if props.readonly {
                { config_field!(form_state.form, translate.t(LABEL_PROVIDER_NAME), name) }
            } else {
                { edit_field_text!(form_state, translate.t(LABEL_PROVIDER_NAME), name, ProviderFormAction::Name) }
            }
            { config_field_child!(translate.t(LABEL_PROVIDER_URLS), "PROVIDER_FORM.URLS", {
                html! {
                    <TagList
                        tags={(*urls_state).clone()}
                        readonly={props.readonly}
                        placeholder={translate.t(LABEL_ADD_URL)}
                        on_change={handle_urls_change}
                    />
                }
            })}
            if props.readonly {
                { config_field_child!(
                    translate.t(LABEL_PROVIDER_URL_SELECTION_POLICY),
                    "PROVIDER_FORM.URL_SELECTION_POLICY",
                    { html! { <span class="tp__form-field__value">{translate.t(provider_url_selection_policy_label_key(form_state.form.provider_url_selection_policy))}</span> } }
                ) }
            } else {
                { config_field_child!(translate.t(LABEL_PROVIDER_URL_SELECTION_POLICY), "PROVIDER_FORM.URL_SELECTION_POLICY", {
                    html! {
                        <Select
                            name={"provider_url_selection_policy"} aria_label={Some(translate.t(LABEL_PROVIDER_URL_SELECTION_POLICY))}
                            multi_select={false}
                            on_select={handle_provider_policy_select}
                            options={provider_url_selection_policy_options}
                        />
                    }
                })}
            }
            if let Some(validation_error) = &*validation_error {
                <div class="tp__form-field">
                    <small>{ validation_error.clone() }</small>
                </div>
            }

            <h1> { translate.t(LABEL_PROVIDER_DNS) } </h1>
            if props.readonly {
                { config_field_bool!(dns_state.form, translate.t(LABEL_DNS_ENABLED), enabled) }
                <div class="tp__config-view__cols-2">
                    { config_field_child!(translate.t(LABEL_DNS_REFRESH_SECS), "PROVIDER_DNS.REFRESH_SECS", { html! { <span class="tp__form-field__value">{dns_state.form.refresh_secs.to_string()}</span> } }) }
                    { config_field_child!(
                        translate.t(LABEL_DNS_MAX_ADDRS),
                        "PROVIDER_DNS.MAX_ADDRS",
                        { html! { <span class="tp__form-field__value">{dns_state.form.max_addrs.map_or_else(String::new, |value| value.to_string())}</span> } }
                    ) }
                </div>
                { config_field_child!(translate.t(LABEL_DNS_PREFER), "PROVIDER_FORM.DNS.PREFER", { html! { <span class="tp__form-field__value">{dns_prefer_to_id(dns_state.form.prefer).to_string()}</span> } }) }
                { config_field_child!(
                    translate.t(LABEL_DNS_SCHEMES),
                    "PROVIDER_FORM.DNS.SCHEMES",
                    { html! { <span class="tp__form-field__value">{
                        dns_state.form.schemes.as_ref().map_or_else(String::new, |schemes| {
                            let mut result = String::new();
                            for scheme in schemes {
                                if !result.is_empty() {
                                    result.push_str(", ");
                                }
                                result.push_str(scheme_to_id(*scheme));
                            }
                            result
                        })
                    }</span> } }
                ) }
                { config_field_bool!(dns_state.form, translate.t(LABEL_DNS_KEEP_VHOST), keep_vhost) }
                { config_field_child!(
                    translate.t(LABEL_DNS_ON_RESOLVE_ERROR),
                    "PROVIDER_FORM.DNS.ON_RESOLVE_ERROR",
                    { html! { <span class="tp__form-field__value">{on_resolve_error_to_id(dns_state.form.on_resolve_error).to_string()}</span> } }
                ) }
                { config_field_child!(
                    translate.t(LABEL_DNS_ON_CONNECT_ERROR),
                    "PROVIDER_FORM.DNS.ON_CONNECT_ERROR",
                    { html! { <span class="tp__form-field__value">{on_connect_error_to_id(dns_state.form.on_connect_error).to_string()}</span> } }
                ) }
            } else {
                <>
                    { edit_field_bool!(dns_state, translate.t(LABEL_DNS_ENABLED), enabled, ProviderDnsFormAction::Enabled) }
                    <div class="tp__config-view__cols-2">
                        { edit_field_number_u64!(dns_state, translate.t(LABEL_DNS_REFRESH_SECS), refresh_secs, ProviderDnsFormAction::RefreshSecs) }
                        <div class="tp__form-field tp__form-field__number">
                            <crate::app::components::number_input::NumberInput
                                label={Some(translate.t(LABEL_DNS_MAX_ADDRS))}
                                name={"dns_max_addrs"}
                                field_id={Some("PROVIDER_DNS.MAX_ADDRS".to_string())}
                                value={dns_state.form.max_addrs.map(|v| i64::try_from(v).unwrap_or(i64::MAX))}
                                on_change={Callback::from({
                                    let dns_state = dns_state.clone();
                                    move |value: Option<i64>| {
                                        let parsed = value.and_then(|v| usize::try_from(v).ok());
                                        dns_state.dispatch(ProviderDnsFormAction::MaxAddrs(parsed));
                                    }
                                })}
                            />
                        </div>
                    </div>
                    { config_field_child!(translate.t(LABEL_DNS_PREFER), "PROVIDER_FORM.DNS.PREFER", {
                        html! {
                            <Select
                                name={"provider_dns_prefer"} aria_label={Some(translate.t(LABEL_DNS_PREFER))}
                                multi_select={false}
                                on_select={handle_dns_prefer_select}
                                options={dns_prefer_options}
                            />
                        }
                    })}
                    { config_field_child!(translate.t(LABEL_DNS_SCHEMES), "PROVIDER_FORM.DNS.SCHEMES", {
                        html! {
                            <Select
                                name={"provider_dns_schemes"} aria_label={Some(translate.t(LABEL_DNS_SCHEMES))}
                                multi_select={true}
                                on_select={handle_dns_schemes_select}
                                options={dns_scheme_options}
                            />
                        }
                    })}
                    { edit_field_bool!(dns_state, translate.t(LABEL_DNS_KEEP_VHOST), keep_vhost, ProviderDnsFormAction::KeepVhost) }
                    { config_field_child!(translate.t(LABEL_DNS_ON_RESOLVE_ERROR), "PROVIDER_FORM.DNS.ON_RESOLVE_ERROR", {
                        html! {
                            <Select
                                name={"provider_dns_on_resolve_error"} aria_label={Some(translate.t(LABEL_DNS_ON_RESOLVE_ERROR))}
                                multi_select={false}
                                on_select={handle_dns_on_resolve_error_select}
                                options={dns_on_resolve_error_options}
                            />
                        }
                    })}
                    { config_field_child!(translate.t(LABEL_DNS_ON_CONNECT_ERROR), "PROVIDER_FORM.DNS.ON_CONNECT_ERROR", {
                        html! {
                            <Select
                                name={"provider_dns_on_connect_error"} aria_label={Some(translate.t(LABEL_DNS_ON_CONNECT_ERROR))}
                                multi_select={false}
                                on_select={handle_dns_on_connect_error_select}
                                options={dns_on_connect_error_options}
                            />
                        }
                    })}
                </>
            }
            <div class="tp__form-page__toolbar">
                <TextButton
                    class="secondary"
                    name="cancel_provider"
                    icon="Cancel"
                    title={translate.t("LABEL.CANCEL")}
                    onclick={handle_cancel}
                />
                if !props.readonly {
                    <TextButton
                        class="primary"
                        name="submit_provider"
                        icon="Accept"
                        title={translate.t("LABEL.SUBMIT")}
                        onclick={handle_submit}
                        disabled={!form_valid}
                    />
                }
            </div>
        </Card>
    }
}
