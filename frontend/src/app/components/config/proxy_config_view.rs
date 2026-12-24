use crate::{
    app::{
        components::{
            config::{
                config_page::{ConfigForm, ConfigPage},
                config_view_context::ConfigViewContext,
                use_emit_config_form, use_emit_mapped,
            },
            input::Input,
            menu_item::MenuItem,
            popup_menu::PopupMenu,
            select::Select,
            selection_vec, Card, Chip, CustomDialog, DropDownOption, DropDownSelection, IconButton, NoContent, Table,
            TableColumn, TableDefinition, TextButton, ToggleSwitch,
        },
        context::ConfigContext,
    },
    config_field, config_field_child, config_field_optional, config_field_optional_hide, edit_field_text,
    edit_field_text_option, generate_form_reducer, html_if,
    i18n::use_translation,
    use_default_form_reducer,
};
use shared::model::{NamedProxyConfigDto, ProxyConfigDto, SortOrder, SourcesConfigDto};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    rc::Rc,
    str::FromStr,
};
use yew::prelude::*;

const LABEL_URL: &str = "LABEL.URL";
const LABEL_USERNAME: &str = "LABEL.USERNAME";
const LABEL_PASSWORD: &str = "LABEL.PASSWORD";
const LABEL_NAME: &str = "LABEL.NAME";
const LABEL_DIRECT: &str = "LABEL.DIRECT";
const LABEL_PROVIDERS: &str = "LABEL.PROVIDERS";
const LABEL_INPUTS: &str = "LABEL.INPUTS";
const LABEL_ALIASES: &str = "LABEL.ALIASES";
const LABEL_GLOBAL_PROXY: &str = "LABEL.GLOBAL_PROXY";
const LABEL_NAMED_PROXIES: &str = "LABEL.NAMED_PROXIES";
const LABEL_ADD_PROXY: &str = "LABEL.ADD_PROXY";

crate::app::components::define_table_columns! {
    enum NamedProxyColumn {
        Actions => ("actions", "TABLE_COLUMNS.ACTIONS") {
            can_hide: false,
            content: false,
            header_label: Some("LABEL.EMPTY"),
        },
        Name => ("name", "LABEL.NAME") { can_hide: false },
        Direct => ("direct", "LABEL.DIRECT"),
        Url => ("url", "LABEL.URL"),
        Providers => ("providers", "LABEL.PROVIDERS"),
        Inputs => ("inputs", "LABEL.INPUTS"),
        Aliases => ("aliases", "LABEL.ALIASES"),
    }
}

fn proxy_columns(editable: bool) -> Vec<TableColumn> {
    let mut columns = NamedProxyColumn::columns();
    for (kind, column) in NamedProxyColumn::ALL.iter().zip(&mut columns) {
        if *kind == NamedProxyColumn::Actions {
            column.available = editable;
        }
    }
    columns
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, strum_macros::Display, strum_macros::EnumString)]
enum ProxyTableAction {
    Delete,
    Edit,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum ProxyDialogMode {
    Add,
    Edit(usize),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct NamedProxiesFormData {
    pub proxies: Vec<NamedProxyConfigDto>,
}

generate_form_reducer!(
    state: ProxyConfigFormState { form: ProxyConfigDto },
    action_name: ProxyConfigFormAction,
    fields {
        Url => url: String,
        Username => username: Option<String>,
        Password => password: Option<String>,
    }
);

generate_form_reducer!(
    state: NamedProxiesFormState { form: NamedProxiesFormData },
    action_name: NamedProxiesFormAction,
    fields {
        Proxies => proxies: Vec<NamedProxyConfigDto>,
    }
);

fn build_default_named_proxy(existing: &[NamedProxyConfigDto]) -> NamedProxyConfigDto {
    let mut index = existing.len() + 1;
    loop {
        let name = format!("proxy_{index}");
        if !existing.iter().any(|proxy| proxy.name == name) {
            return NamedProxyConfigDto { name, ..Default::default() };
        }
        index += 1;
    }
}

fn proxy_name_exists(proxies: &[NamedProxyConfigDto], name: &str, ignore_index: Option<usize>) -> bool {
    proxies
        .iter()
        .enumerate()
        .any(|(idx, proxy)| ignore_index.is_none_or(|ignore_idx| idx != ignore_idx) && proxy.name == name)
}

#[derive(Default)]
struct SourceAssignmentChoices {
    providers: Vec<String>,
    inputs: Vec<String>,
    aliases: Vec<String>,
}

fn collect_source_choices(sources: Option<&SourcesConfigDto>) -> SourceAssignmentChoices {
    let Some(sources) = sources else {
        return SourceAssignmentChoices::default();
    };
    let providers = sources
        .provider
        .iter()
        .flatten()
        .map(|p| p.name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let inputs = sources
        .inputs
        .iter()
        .map(|i| i.name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let aliases = sources
        .inputs
        .iter()
        .flat_map(|i| i.aliases.iter().flatten())
        .map(|a| a.name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    SourceAssignmentChoices { providers, inputs, aliases }
}

#[derive(Default)]
struct ProxyObjectOwners {
    providers: HashMap<String, String>,
    inputs: HashMap<String, String>,
    aliases: HashMap<String, String>,
}

fn collect_other_owners(proxies: &[NamedProxyConfigDto], ignore_index: Option<usize>) -> ProxyObjectOwners {
    let mut owners = ProxyObjectOwners::default();
    for (idx, proxy) in proxies.iter().enumerate() {
        if ignore_index.is_some_and(|ignore_idx| idx == ignore_idx) {
            continue;
        }
        for name in &proxy.providers {
            owners.providers.entry(name.clone()).or_insert_with(|| proxy.name.clone());
        }
        for name in &proxy.inputs {
            owners.inputs.entry(name.clone()).or_insert_with(|| proxy.name.clone());
        }
        for name in &proxy.aliases {
            owners.aliases.entry(name.clone()).or_insert_with(|| proxy.name.clone());
        }
    }
    owners
}

fn build_assignment_options(
    available: &[String],
    selected: &[String],
    other_owners: &HashMap<String, String>,
) -> (Rc<Vec<DropDownOption>>, Rc<HashSet<String>>) {
    let mut all_names = BTreeSet::new();
    for name in available {
        all_names.insert(name.clone());
    }
    for name in selected {
        if !name.trim().is_empty() {
            all_names.insert(name.clone());
        }
    }

    let selected_set: HashSet<&str> = selected.iter().map(String::as_str).collect();
    let mut options = Vec::with_capacity(all_names.len());
    let mut disabled = HashSet::new();

    for name in all_names {
        let is_selected = selected_set.contains(name.as_str());
        let owner = other_owners.get(&name);
        if owner.is_some() && !is_selected {
            disabled.insert(name.clone());
        }
        let label = match owner {
            Some(owner_name) => html! {
                <span class="tp__proxy-dialog__option-assigned">
                    <span>{ name.clone() }</span>
                    <span class="tp__proxy-dialog__option-owner">{ format!("({owner_name})") }</span>
                </span>
            },
            None => html! { <span>{ name.clone() }</span> },
        };
        options.push(DropDownOption::new(&name, label, is_selected));
    }

    (Rc::new(options), Rc::new(disabled))
}

fn find_assigned_conflict(selected: &[String], other_owners: &HashMap<String, String>) -> Option<(String, String)> {
    selected.iter().find_map(|name| other_owners.get(name).map(|owner| (name.clone(), owner.clone())))
}

fn validate_and_prepare_proxy(
    proxy: &mut NamedProxyConfigDto,
    existing: &[NamedProxyConfigDto],
    ignore_index: Option<usize>,
    translate: impl Fn(&str) -> String,
) -> Result<(), String> {
    proxy.name = proxy.name.trim().to_string();
    if proxy.name.is_empty() {
        return Err(translate("MESSAGES.VALIDATION.PROXY_NAME_REQUIRED"));
    }
    if proxy.name.eq_ignore_ascii_case("default") {
        return Err(translate("MESSAGES.VALIDATION.PROXY_NAME_RESERVED"));
    }
    if proxy_name_exists(existing, &proxy.name, ignore_index) {
        return Err(translate("MESSAGES.VALIDATION.PROXY_NAME_DUPLICATE").replace("{name}", &proxy.name));
    }
    if proxy.direct {
        proxy.url = None;
        proxy.username = None;
        proxy.password = None;
    } else {
        if proxy.url.as_deref().is_none_or(|url| url.trim().is_empty()) {
            return Err(translate("MESSAGES.VALIDATION.PROXY_URL_REQUIRED"));
        }
        let has_user = proxy.username.as_deref().is_some_and(|u| !u.trim().is_empty());
        let has_pass = proxy.password.as_deref().is_some_and(|p| !p.trim().is_empty());
        if has_user != has_pass {
            return Err(translate("MESSAGES.VALIDATION.PROXY_CREDENTIALS_INCOMPLETE"));
        }
    }

    let owners = collect_other_owners(existing, ignore_index);
    for (selected, owner_map) in
        [(&proxy.providers, &owners.providers), (&proxy.inputs, &owners.inputs), (&proxy.aliases, &owners.aliases)]
    {
        if let Some((object_name, owner_proxy)) = find_assigned_conflict(selected, owner_map) {
            return Err(translate("MESSAGES.VALIDATION.PROXY_OBJECT_ALREADY_ASSIGNED")
                .replace("{object}", &object_name)
                .replace("{proxy}", &owner_proxy));
        }
    }

    proxy.prepare().map_err(|err| err.to_string())
}

fn render_chips(values: &[String]) -> Html {
    if values.is_empty() {
        html! {}
    } else {
        html! {
            <div class="tp__proxy-config-view__chips">
                { for values.iter().map(|v| html! { <Chip label={v.clone()} /> }) }
            </div>
        }
    }
}

fn make_field_handler<F>(dialog_form: &UseStateHandle<NamedProxyConfigDto>, updater: F) -> Callback<String>
where
    F: Fn(&mut NamedProxyConfigDto, String) + 'static,
{
    let dialog_form = dialog_form.clone();
    Callback::from(move |value: String| {
        let mut form = (*dialog_form).clone();
        updater(&mut form, value);
        dialog_form.set(form);
    })
}

#[component]
pub fn ProxyConfigView() -> Html {
    let translate = use_translation();
    let config_ctx = use_context::<ConfigContext>().expect("ConfigContext not found");
    let config_view_ctx = use_context::<ConfigViewContext>().expect("ConfigViewContext not found");
    let edit_mode = *config_view_ctx.edit_mode;

    let form_state: UseReducerHandle<ProxyConfigFormState> =
        use_default_form_reducer!(ProxyConfigFormState { form: ProxyConfigDto::default() });
    let proxies_state: UseReducerHandle<NamedProxiesFormState> =
        use_default_form_reducer!(NamedProxiesFormState { form: NamedProxiesFormData::default() });

    let dialog_mode = use_state(|| None::<ProxyDialogMode>);
    let dialog_form = use_state(NamedProxyConfigDto::default);
    let dialog_error = use_state(|| None::<String>);
    let popup_is_open = use_state(|| false);
    let popup_anchor_ref = use_state(|| None::<web_sys::Element>);
    let selected_proxy_index = use_state(|| None::<usize>);

    let view_columns = use_memo((), |()| proxy_columns(false));
    let edit_columns = use_memo((), |()| proxy_columns(true));

    {
        use_emit_config_form(&form_state, config_view_ctx.on_form_change.clone(), ConfigForm::Proxy);
    }
    {
        use_emit_mapped(
            (proxies_state.form.proxies.clone(), proxies_state.modified()),
            config_view_ctx.on_form_change.clone(),
            |(proxies, modified)| ConfigForm::Proxies(modified, proxies),
        );
    }

    {
        let form_state = form_state.clone();
        let proxies_state = proxies_state.clone();
        let proxy_config = config_ctx.config.as_ref().and_then(|c| c.config.proxy.clone());
        let proxies_config = config_ctx.config.as_ref().and_then(|c| c.config.proxies.clone());
        use_effect_with((proxy_config, proxies_config, edit_mode), move |(proxy_cfg, proxies_cfg, _mode)| {
            if let Some(proxy) = proxy_cfg {
                form_state.dispatch(ProxyConfigFormAction::SetAll(proxy.clone()));
            } else {
                form_state.dispatch(ProxyConfigFormAction::SetAll(ProxyConfigDto::default()));
            }
            proxies_state.dispatch(NamedProxiesFormAction::SetAll(NamedProxiesFormData {
                proxies: proxies_cfg.clone().unwrap_or_default(),
            }));
            || ()
        });
    }

    let source_choices =
        use_memo(config_ctx.config.clone(), |config| collect_source_choices(config.as_ref().map(|c| &c.sources)));

    let handle_popup_onclick = {
        let popup_anchor_ref = popup_anchor_ref.clone();
        let popup_is_open = popup_is_open.clone();
        let selected_proxy_index = selected_proxy_index.clone();
        Callback::from(move |(row, event): (usize, MouseEvent)| {
            if let Some(target) = event.target_dyn_into::<web_sys::Element>() {
                selected_proxy_index.set(Some(row));
                popup_anchor_ref.set(Some(target));
                popup_is_open.set(true);
            }
        })
    };

    let handle_popup_close = {
        let popup_is_open = popup_is_open.clone();
        Callback::from(move |()| popup_is_open.set(false))
    };

    let handle_menu_click = {
        let popup_is_open = popup_is_open.clone();
        let selected_proxy_index = selected_proxy_index.clone();
        let proxies_state = proxies_state.clone();
        let dialog_mode = dialog_mode.clone();
        let dialog_form = dialog_form.clone();
        let dialog_error = dialog_error.clone();
        Callback::from(move |(name, _): (String, MouseEvent)| {
            if let (Ok(action), Some(index)) = (ProxyTableAction::from_str(&name), *selected_proxy_index) {
                match action {
                    ProxyTableAction::Delete => {
                        let mut list = proxies_state.form.proxies.clone();
                        if index < list.len() {
                            list.remove(index);
                            proxies_state.dispatch(NamedProxiesFormAction::Proxies(list));
                        }
                    }
                    ProxyTableAction::Edit => {
                        if let Some(proxy) = proxies_state.form.proxies.get(index) {
                            dialog_form.set(proxy.clone());
                            dialog_error.set(None);
                            dialog_mode.set(Some(ProxyDialogMode::Edit(index)));
                        }
                    }
                }
            }
            popup_is_open.set(false);
        })
    };

    let handle_add_proxy = {
        let proxies_state = proxies_state.clone();
        let dialog_mode = dialog_mode.clone();
        let dialog_form = dialog_form.clone();
        let dialog_error = dialog_error.clone();
        Callback::from(move |_| {
            dialog_form.set(build_default_named_proxy(&proxies_state.form.proxies));
            dialog_error.set(None);
            dialog_mode.set(Some(ProxyDialogMode::Add));
        })
    };

    let handle_dialog_close = {
        let dialog_mode = dialog_mode.clone();
        let dialog_error = dialog_error.clone();
        Callback::from(move |()| {
            dialog_error.set(None);
            dialog_mode.set(None);
        })
    };

    let handle_dialog_cancel = {
        let handle_dialog_close = handle_dialog_close.clone();
        Callback::from(move |_| handle_dialog_close.emit(()))
    };

    let handle_name_change = make_field_handler(&dialog_form, |form, value| form.name = value);
    let handle_url_change = make_field_handler(&dialog_form, |form, value| {
        form.url = if value.trim().is_empty() { None } else { Some(value) };
    });
    let handle_username_change = make_field_handler(&dialog_form, |form, value| {
        form.username = if value.trim().is_empty() { None } else { Some(value) };
    });
    let handle_password_change = make_field_handler(&dialog_form, |form, value| {
        form.password = if value.trim().is_empty() { None } else { Some(value) };
    });

    let handle_direct_change = {
        let dialog_form = dialog_form.clone();
        Callback::from(move |direct: bool| {
            let mut form = (*dialog_form).clone();
            form.direct = direct;
            dialog_form.set(form);
        })
    };

    let handle_providers_select = {
        let dialog_form = dialog_form.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| {
            let mut form = (*dialog_form).clone();
            form.providers = selection_vec(selection);
            dialog_form.set(form);
        })
    };

    let handle_inputs_select = {
        let dialog_form = dialog_form.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| {
            let mut form = (*dialog_form).clone();
            form.inputs = selection_vec(selection);
            dialog_form.set(form);
        })
    };

    let handle_aliases_select = {
        let dialog_form = dialog_form.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| {
            let mut form = (*dialog_form).clone();
            form.aliases = selection_vec(selection);
            dialog_form.set(form);
        })
    };

    let handle_dialog_save = {
        let dialog_mode = dialog_mode.clone();
        let dialog_form = dialog_form.clone();
        let dialog_error = dialog_error.clone();
        let proxies_state = proxies_state.clone();
        let translate = translate.clone();
        Callback::from(move |_| {
            let Some(mode) = *dialog_mode else {
                return;
            };
            let ignore_index = match mode {
                ProxyDialogMode::Add => None,
                ProxyDialogMode::Edit(index) => Some(index),
            };
            let mut proxy = (*dialog_form).clone();
            if let Err(message) =
                validate_and_prepare_proxy(&mut proxy, &proxies_state.form.proxies, ignore_index, |key| {
                    translate.t(key)
                })
            {
                dialog_error.set(Some(message));
                return;
            }

            let mut list = proxies_state.form.proxies.clone();
            match mode {
                ProxyDialogMode::Add => list.push(proxy),
                ProxyDialogMode::Edit(index) => {
                    if let Some(slot) = list.get_mut(index) {
                        *slot = proxy;
                    }
                }
            }
            proxies_state.dispatch(NamedProxiesFormAction::Proxies(list));
            dialog_error.set(None);
            dialog_mode.set(None);
        })
    };

    // Ctrl/Cmd+S saves the dialog draft and must not reach the config view shortcut.
    let handle_dialog_key_down = {
        let handle_dialog_save = handle_dialog_save.clone();
        Callback::from(move |event: KeyboardEvent| {
            if is_save_shortcut(&event.key(), event.ctrl_key(), event.meta_key()) {
                event.prevent_default();
                event.stop_propagation();
                if !event.repeat() {
                    handle_dialog_save.emit(String::new());
                }
            }
        })
    };

    let render_header_cell = {
        let translate = translate.clone();
        Callback::<usize, Html>::from(move |col| match NamedProxyColumn::from_index(col) {
            Some(NamedProxyColumn::Actions) | None => html! {},
            Some(column) => html! { { translate.t(column.header_label()) } },
        })
    };

    let render_data_cell = {
        let popup_onclick = handle_popup_onclick.clone();
        let translate = translate.clone();
        Callback::<(usize, usize, Rc<NamedProxyConfigDto>), Html>::from(
            move |(row, col, dto): (usize, usize, Rc<NamedProxyConfigDto>)| match NamedProxyColumn::from_index(col) {
                Some(NamedProxyColumn::Actions) => {
                    if !edit_mode {
                        return html! {};
                    }
                    let popup_onclick = popup_onclick.clone();
                    let actions_label = translate.t("LABEL.ACTIONS");
                    html! {
                        <IconButton
                            name={format!("proxy-actions-{row}")}
                            icon="Popup"
                            hint={actions_label.clone()}
                            aria_label={Some(format!("{actions_label}: {}", dto.name))}
                            onclick={Callback::from(move |(_name, event): (String, MouseEvent)| {
                                popup_onclick.emit((row, event));
                            })}
                        />
                    }
                }
                Some(NamedProxyColumn::Name) => html! { &dto.name },
                Some(NamedProxyColumn::Direct) => {
                    html! {
                        <ToggleSwitch
                            value={dto.direct}
                            readonly={true}
                            compact={true}
                            aria_label={Some(format!("{} {}", translate.t(LABEL_DIRECT), dto.name))}
                        />
                    }
                }
                Some(NamedProxyColumn::Url) => {
                    if dto.direct {
                        html! {}
                    } else {
                        html! { dto.url.as_deref().unwrap_or("") }
                    }
                }
                Some(NamedProxyColumn::Providers) => render_chips(&dto.providers),
                Some(NamedProxyColumn::Inputs) => render_chips(&dto.inputs),
                Some(NamedProxyColumn::Aliases) => render_chips(&dto.aliases),
                _ => html! {},
            },
        )
    };

    let table_definition = {
        let columns = if edit_mode { edit_columns.clone() } else { view_columns.clone() };
        let on_sort = Callback::<Option<(usize, SortOrder)>, ()>::from(move |_args| {});
        let proxies = proxies_state.form.proxies.clone();
        use_memo((proxies, edit_mode, translate.clone()), move |(proxies, _edit_mode, _translate)| TableDefinition::<
            NamedProxyConfigDto,
        > {
            table_id: "config.proxies".into(),
            columns: columns.clone(),
            row_key: Callback::from(|(idx, item): (usize, Rc<NamedProxyConfigDto>)| {
                format!("{idx}:{}", item.name).into()
            }),
            items: if proxies.is_empty() {
                None
            } else {
                Some(Rc::new(proxies.iter().map(|p| Rc::new(p.clone())).collect()))
            },
            on_sort,
            render_header_cell: render_header_cell.clone(),
            render_data_cell: render_data_cell.clone(),
        })
    };

    let dialog_html = if let Some(mode) = *dialog_mode {
        let title = match mode {
            ProxyDialogMode::Add => translate.t(LABEL_ADD_PROXY),
            ProxyDialogMode::Edit(_) => format!("{} {}", translate.t("LABEL.EDIT"), translate.t("LABEL.PROXY")),
        };
        let ignore_index = match mode {
            ProxyDialogMode::Add => None,
            ProxyDialogMode::Edit(index) => Some(index),
        };
        let other_owners = collect_other_owners(&proxies_state.form.proxies, ignore_index);
        let (provider_options, disabled_providers) =
            build_assignment_options(&source_choices.providers, &dialog_form.providers, &other_owners.providers);
        let (input_options, disabled_inputs) =
            build_assignment_options(&source_choices.inputs, &dialog_form.inputs, &other_owners.inputs);
        let (alias_options, disabled_aliases) =
            build_assignment_options(&source_choices.aliases, &dialog_form.aliases, &other_owners.aliases);

        html! {
            <CustomDialog
                open={true}
                class={Some("tp__proxy-dialog".to_string())}
                modal={true}
                close_on_backdrop_click={false}
                on_close={Some(handle_dialog_close.clone())}
                on_key_down={Some(handle_dialog_key_down.clone())}
            >
                <h2>{title}</h2>
                <div class="tp__proxy-dialog__body">
                    <div class="tp__proxy-dialog__grid">
                        <Input
                            name="proxy_name"
                            field_id={Some("NAMED_PROXY.NAME".to_string())}
                            label={Some(translate.t(LABEL_NAME))}
                            required={true}
                            value={dialog_form.name.clone()}
                            on_change={Some(handle_name_change.clone())}
                        />
                        { config_field_child!(translate.t(LABEL_DIRECT), "NAMED_PROXY.DIRECT", {
                            html! {
                                <ToggleSwitch
                                    value={dialog_form.direct}
                                    on_change={handle_direct_change.clone()}
                                />
                            }
                        }) }
                        { html_if!(!dialog_form.direct, {
                            <>
                                <div class="tp__proxy-dialog__full">
                                    <Input
                                        name="proxy_url"
                                        field_id={Some("NAMED_PROXY.URL".to_string())}
                                        label={Some(translate.t(LABEL_URL))}
                                        required={true}
                                        value={dialog_form.url.clone().unwrap_or_default()}
                                        on_change={Some(handle_url_change.clone())}
                                    />
                                </div>
                                <Input
                                    name="proxy_username"
                                    field_id={Some("NAMED_PROXY.USERNAME".to_string())}
                                    label={Some(translate.t(LABEL_USERNAME))}
                                    value={dialog_form.username.clone().unwrap_or_default()}
                                    on_change={Some(handle_username_change.clone())}
                                />
                                <Input
                                    name="proxy_password"
                                    field_id={Some("NAMED_PROXY.PASSWORD".to_string())}
                                    label={Some(translate.t(LABEL_PASSWORD))}
                                    hidden={true}
                                    value={dialog_form.password.clone().unwrap_or_default()}
                                    on_change={Some(handle_password_change.clone())}
                                />
                            </>
                        }) }
                        <div class="tp__proxy-dialog__full">
                            { config_field_child!(translate.t(LABEL_PROVIDERS), "NAMED_PROXY.PROVIDERS", {
                                html! {
                                    <Select
                                        name="proxy_providers" aria_label={Some(translate.t(LABEL_PROVIDERS))}
                                        multi_select={true}
                                        searchable={true}
                                        options={provider_options}
                                        disabled_ids={Some(disabled_providers)}
                                        on_select={handle_providers_select.clone()}
                                    />
                                }
                            }) }
                        </div>
                        <div class="tp__proxy-dialog__full">
                            { config_field_child!(translate.t(LABEL_INPUTS), "NAMED_PROXY.INPUTS", {
                                html! {
                                    <Select
                                        name="proxy_inputs" aria_label={Some(translate.t(LABEL_INPUTS))}
                                        multi_select={true}
                                        searchable={true}
                                        options={input_options}
                                        disabled_ids={Some(disabled_inputs)}
                                        on_select={handle_inputs_select.clone()}
                                    />
                                }
                            }) }
                        </div>
                        <div class="tp__proxy-dialog__full">
                            { config_field_child!(translate.t(LABEL_ALIASES), "NAMED_PROXY.ALIASES", {
                                html! {
                                    <Select
                                        name="proxy_aliases" aria_label={Some(translate.t(LABEL_ALIASES))}
                                        multi_select={true}
                                        searchable={true}
                                        options={alias_options}
                                        disabled_ids={Some(disabled_aliases)}
                                        on_select={handle_aliases_select.clone()}
                                    />
                                }
                            }) }
                        </div>
                    </div>
                    {
                        if let Some(error) = (*dialog_error).as_ref() {
                            html! {
                                <div class="tp__webui-config-view__info tp__config-view-page__info">
                                    <span class="error">{error.clone()}</span>
                                </div>
                            }
                        } else {
                            html! {}
                        }
                    }
                </div>
                <div class="tp__dialog__toolbar">
                    <TextButton
                        class="secondary"
                        name="cancel_proxy_dialog"
                        icon="Cancel"
                        title={translate.t("LABEL.CANCEL")}
                        onclick={handle_dialog_cancel.clone()}
                    />
                    <TextButton
                        class="primary"
                        name="save_proxy_dialog"
                        icon="Save"
                        title={translate.t("LABEL.SAVE")}
                        onclick={handle_dialog_save.clone()}
                    />
                </div>
            </CustomDialog>
        }
    } else {
        html! {}
    };

    let render_global_proxy = || {
        html! {
            <Card class="tp__config-view__card">
                <div class="tp__proxy-config-view__section-title">{translate.t(LABEL_GLOBAL_PROXY)}</div>
                <div class="tp__proxy-config-view__fields">
                    {
                        if edit_mode {
                            html! {
                                <>
                                    { edit_field_text!(form_state, translate.t(LABEL_URL), url, ProxyConfigFormAction::Url) }
                                    { edit_field_text_option!(form_state, translate.t(LABEL_USERNAME), username, ProxyConfigFormAction::Username) }
                                    { edit_field_text_option!(form_state, translate.t(LABEL_PASSWORD), password, ProxyConfigFormAction::Password, true) }
                                </>
                            }
                        } else {
                            html! {
                                <>
                                    { config_field!(form_state.form, translate.t(LABEL_URL), url) }
                                    { config_field_optional!(form_state.form, translate.t(LABEL_USERNAME), username) }
                                    { config_field_optional_hide!(form_state.form, translate.t(LABEL_PASSWORD), password) }
                                </>
                            }
                        }
                    }
                </div>
            </Card>
        }
    };

    let render_named_proxies = || {
        html! {
            <Card class="tp__config-view__card">
                <div class="tp__proxy-config-view__section-header">
                    <div class="tp__proxy-config-view__section-title">{translate.t(LABEL_NAMED_PROXIES)}</div>
                    { html_if!(edit_mode, {
                        <TextButton
                            class="primary"
                            name="add_proxy"
                            icon="Add"
                            title={translate.t(LABEL_ADD_PROXY)}
                            onclick={handle_add_proxy.clone()}
                        />
                    }) }
                </div>
                {
                    if proxies_state.form.proxies.is_empty() {
                        html! {
                            <NoContent
                                text={translate.t("MESSAGES.EMPTY_STATE.NAMED_PROXIES_TITLE")}
                                hint={translate.t("MESSAGES.EMPTY_STATE.NAMED_PROXIES_HINT")}
                            />
                        }
                    } else {
                        html! { <Table::<NamedProxyConfigDto> definition={table_definition} /> }
                    }
                }
                <PopupMenu is_open={*popup_is_open} anchor_ref={(*popup_anchor_ref).clone()} on_close={handle_popup_close.clone()}>
                    <MenuItem
                        icon="Delete"
                        name={ProxyTableAction::Delete.to_string()}
                        label={translate.t("LABEL.DELETE")}
                        onclick={handle_menu_click.clone()}
                        class="tp__delete_action"
                    />
                    <MenuItem
                        icon="Edit"
                        name={ProxyTableAction::Edit.to_string()}
                        label={translate.t("LABEL.EDIT")}
                        onclick={handle_menu_click.clone()}
                    />
                </PopupMenu>
            </Card>
        }
    };

    html! {
        <div class="tp__proxy-config-view tp__config-view-page">
            <div class="tp__config-view-page__title">{translate.t(ConfigPage::Proxy.title_key())}</div>
            <div class="tp__proxy-config-view__body tp__config-view-page__body">
                { render_global_proxy() }
                { render_named_proxies() }
            </div>
            {dialog_html}
        </div>
    }
}

fn is_save_shortcut(key: &str, ctrl: bool, meta: bool) -> bool { key.eq_ignore_ascii_case("s") && (ctrl || meta) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_shortcut_needs_ctrl_or_meta() {
        assert!(is_save_shortcut("s", true, false));
        assert!(is_save_shortcut("S", false, true));
        assert!(!is_save_shortcut("s", false, false));
        assert!(!is_save_shortcut("a", true, false));
    }

    use shared::model::{ConfigInputAliasDto, ConfigInputDto, ConfigProviderDto};

    fn named_proxy(name: &str, direct: bool) -> NamedProxyConfigDto {
        NamedProxyConfigDto {
            name: name.to_string(),
            direct,
            url: (!direct).then(|| format!("http://127.0.0.1:8080/{name}")),
            ..Default::default()
        }
    }

    #[test]
    fn collect_source_choices_extracts_sorted_unique_names() {
        let sources = SourcesConfigDto {
            provider: Some(vec![
                ConfigProviderDto {
                    name: "prov_b".into(),
                    urls: vec!["http://b.example".into()],
                    provider_url_selection_policy: Default::default(),
                    dns: None,
                },
                ConfigProviderDto {
                    name: "prov_a".into(),
                    urls: vec!["http://a.example".into()],
                    provider_url_selection_policy: Default::default(),
                    dns: None,
                },
            ]),
            inputs: vec![ConfigInputDto {
                name: "input_1".into(),
                url: "http://input.example".to_string(),
                aliases: Some(vec![
                    ConfigInputAliasDto {
                        name: "alias_2".into(),
                        url: "http://a2.example".to_string(),
                        ..Default::default()
                    },
                    ConfigInputAliasDto {
                        name: "alias_1".into(),
                        url: "http://a1.example".to_string(),
                        ..Default::default()
                    },
                ]),
                ..ConfigInputDto::default()
            }],
            ..Default::default()
        };

        let choices = collect_source_choices(Some(&sources));
        assert_eq!(choices.providers, vec!["prov_a", "prov_b"]);
        assert_eq!(choices.inputs, vec!["input_1"]);
        assert_eq!(choices.aliases, vec!["alias_1", "alias_2"]);
    }

    #[test]
    fn assignment_options_disable_objects_owned_by_other_proxies_unless_selected() {
        let mut other = named_proxy("vpn", false);
        other.inputs = vec!["input_a".to_string()];
        let owners = collect_other_owners(&[other], None);

        let available = vec!["input_a".to_string(), "input_b".to_string()];
        let (options, disabled) = build_assignment_options(&available, &["input_b".to_string()], &owners.inputs);
        assert_eq!(options.len(), 2);
        assert!(!options[0].selected);
        assert!(options[1].selected);
        assert!(disabled.contains("input_a"));
        assert!(!disabled.contains("input_b"));

        // If an item is already selected on the edited proxy, keep it enabled so it can be unchecked.
        let (_options, disabled_when_selected) =
            build_assignment_options(&available, &["input_a".to_string()], &owners.inputs);
        assert!(!disabled_when_selected.contains("input_a"));
    }

    #[test]
    fn validate_and_prepare_proxy_enforces_rules() {
        let mut existing = vec![named_proxy("vpn", false)];
        existing[0].inputs = vec!["input_a".to_string()];

        let translate = |key: &str| key.to_string();

        let mut reserved = named_proxy("Default", false);
        assert!(validate_and_prepare_proxy(&mut reserved, &existing, None, translate).is_err());

        let mut dup = named_proxy("vpn", true);
        assert!(validate_and_prepare_proxy(&mut dup, &existing, None, translate).is_err());

        let mut missing_url = NamedProxyConfigDto { name: "new_p".to_string(), direct: false, ..Default::default() };
        assert!(validate_and_prepare_proxy(&mut missing_url, &existing, None, translate).is_err());

        let mut conflict = named_proxy("lan", true);
        conflict.inputs = vec!["input_a".to_string()];
        assert!(validate_and_prepare_proxy(&mut conflict, &existing, None, translate).is_err());

        let mut ok_direct = named_proxy("lan", true);
        ok_direct.url = Some("http://ignored".to_string());
        ok_direct.inputs = vec!["input_b".to_string()];
        assert!(validate_and_prepare_proxy(&mut ok_direct, &existing, None, translate).is_ok());
        assert!(ok_direct.url.is_none());
    }
}
