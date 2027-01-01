use crate::{
    app::components::{
        convert_bool_to_chip_style, format_age_secs, make_translated_header_callback, AppIcon, BatchInputContentView,
        Chip, EpgConfigView, HideContent, IconButton, InputHeaders, InputOptions, InputTypeView, RevealContent, Table,
        TableDefinition,
    },
    html_if,
    i18n::{use_translation, YewI18n},
};
use shared::{
    model::{
        ConfigInputAliasDto, ConfigInputDto, ProviderAccountInfoDto, ProviderAccountInfoSource, ProxyUserStatus,
        SortOrder,
    },
    utils::{current_time_secs, unix_ts_to_str},
};
use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};
use yew::prelude::*;

crate::app::components::define_table_columns! {
    enum InputColumn {
        Enabled => ("enabled", "LABEL.ENABLED"),
        Name => ("name", "LABEL.NAME") { can_hide: false },
        InputType => ("input_type", "LABEL.INPUT_TYPE"),
        Url => ("url", "LABEL.URL"),
        Username => ("username", "LABEL.USERNAME"),
        Password => ("password", "LABEL.PASSWORD"),
        Persist => ("persist", "LABEL.PERSIST"),
        Options => ("options", "LABEL.OPTIONS"),
        Priority => ("priority", "LABEL.PRIORITY"),
        MaxConnections => ("max_connections", "LABEL.MAX_CONNECTIONS"),
        Method => ("method", "LABEL.METHOD"),
        Epg => ("epg", "LABEL.EPG"),
        Headers => ("headers", "LABEL.HEADERS"),
        Provider => ("provider", "LABEL.PROVIDER"),
        ExpDate => ("exp_date", "LABEL.EXP_DATE"),
    }
}

#[derive(Clone, PartialEq)]
pub enum InputRow {
    Input(Rc<ConfigInputDto>),
    Alias(Rc<ConfigInputAliasDto>, Rc<ConfigInputDto>),
}

#[derive(Properties, PartialEq, Clone)]
pub struct InputTableProps {
    pub inputs: Option<Vec<Rc<InputRow>>>,
    #[prop_or_default]
    pub provider_account_info: Option<Rc<Vec<ProviderAccountInfoDto>>>,
}

fn provider_max_connections_differs(configured: u16, provider: u16) -> bool { provider >= 1 && provider != configured }

/// A provider-reported status that keeps the account from streaming.
fn provider_problem_status(info: &ProviderAccountInfoDto) -> Option<ProxyUserStatus> {
    info.status.filter(|status| !status.is_usable())
}

fn provider_check_error(info: &ProviderAccountInfoDto) -> Option<&str> {
    info.last_check_error.as_deref().map(str::trim).filter(|error| !error.is_empty())
}

/// Appends the account status and check error chips to `content` when the provider reports a problem.
fn with_provider_problems(content: Html, translate: &YewI18n, info: Option<&ProviderAccountInfoDto>) -> Html {
    let status = info.and_then(provider_problem_status);
    let error = info.and_then(provider_check_error);
    if status.is_none() && error.is_none() {
        return content;
    }
    let status_chip = status.map(|status| {
        let label = translate.t("LABEL.PROVIDER_VALUE").replace("{value}", status.as_ref());
        html! { <Chip class="tp__input-table__provider-tag tp__input-table__provider-tag--warn" label={label} /> }
    });
    let error_chip = error.map(|error| {
        html! {
            <Chip class="tp__input-table__provider-tag tp__input-table__provider-tag--error"
                label={translate.t("LABEL.PROVIDER_CHECK_FAILED")} title={error.to_string()} />
        }
    });
    html! {
        <div class="tp__input-table__cell-with-provider">
            { content }
            { for status_chip }
            { for error_chip }
        </div>
    }
}

const fn provider_source_label_key(source: ProviderAccountInfoSource) -> &'static str {
    match source {
        ProviderAccountInfoSource::PlaylistLogin => "LABEL.PROVIDER_SOURCE_PLAYLIST_LOGIN",
        ProviderAccountInfoSource::Panel => "LABEL.PROVIDER_SOURCE_PANEL",
        ProviderAccountInfoSource::AliasCheck => "LABEL.PROVIDER_SOURCE_ALIAS_CHECK",
    }
}

fn format_provider_tooltip(translate: &YewI18n, info: &ProviderAccountInfoDto, now_secs: i64) -> Option<String> {
    let source_text = info.source.map(|source| translate.t(provider_source_label_key(source)));
    let age_text = info.observed_at.or(info.last_check_at).map(|ts| format_age_secs(now_secs.saturating_sub(ts)));

    let base = match (source_text, age_text) {
        (Some(source), Some(age)) => {
            translate.t("LABEL.PROVIDER_TOOLTIP_SOURCE_AGE").replace("{source}", &source).replace("{age}", &age)
        }
        (Some(source), None) => source,
        (None, Some(age)) => age,
        (None, None) => String::new(),
    };

    (!base.is_empty()).then_some(base)
}

fn render_provider_tag(
    translate: &YewI18n,
    value: String,
    info: &ProviderAccountInfoDto,
    warn: bool,
    now_secs: i64,
) -> Html {
    let class = if warn {
        "tp__input-table__provider-tag tp__input-table__provider-tag--warn"
    } else {
        "tp__input-table__provider-tag"
    };
    let label = translate.t("LABEL.PROVIDER_VALUE").replace("{value}", &value);
    let title = format_provider_tooltip(translate, info, now_secs);
    html! { <Chip class={Some(class.to_string())} label={label} title={title} /> }
}

/// What the provider reports about connections: the limit, the live count (already worded), or both.
fn provider_connections_value(max: Option<u16>, active: Option<String>) -> Option<String> {
    match (max, active) {
        (Some(max), Some(active)) => Some(format!("{max}, {active}")),
        (Some(max), None) => Some(max.to_string()),
        (None, active) => active,
    }
}

fn render_max_connections_cell(
    translate: &YewI18n,
    configured: u16,
    info: Option<&ProviderAccountInfoDto>,
    now_secs: i64,
) -> Html {
    let Some(entry) = info else {
        return html! { configured.to_string() };
    };
    let active = entry
        .active_connections
        .map(|count| translate.t("LABEL.PROVIDER_ACTIVE_CONNECTIONS").replace("{count}", &count.to_string()));
    let Some(value) = provider_connections_value(entry.max_connections, active) else {
        return html! { configured.to_string() };
    };
    let differs = entry.max_connections.is_some_and(|max| provider_max_connections_differs(configured, max));
    html! {
        <span class="tp__input-table__cell-with-provider">
            <span>{ configured }</span>
            { render_provider_tag(translate, value, entry, differs, now_secs) }
        </span>
    }
}

fn render_exp_date_cell(
    translate: &YewI18n,
    configured: Option<i64>,
    info: Option<&ProviderAccountInfoDto>,
    now_secs: i64,
) -> Html {
    let configured_html =
        configured.and_then(unix_ts_to_str).map_or_else(|| html! { <AppIcon name="Unlimited" /> }, |s| html! { { s } });
    let Some(entry) = info else {
        return configured_html;
    };
    let Some(provider_exp) = entry.exp_date.and_then(unix_ts_to_str) else {
        return configured_html;
    };
    html! {
        <span class="tp__input-table__cell-with-provider">
            { configured_html }
            { render_provider_tag(translate, provider_exp, entry, false, now_secs) }
        </span>
    }
}

/// Provider observations keyed by input name, then account name, for lookups without allocations.
type ProviderInfoMap = HashMap<String, HashMap<String, ProviderAccountInfoDto>>;

fn index_provider_info(entries: &[ProviderAccountInfoDto]) -> ProviderInfoMap {
    let mut map = ProviderInfoMap::new();
    for entry in entries {
        map.entry(entry.input_name.clone()).or_default().insert(entry.account_name.clone(), entry.clone());
    }
    map
}

fn find_provider_info<'a>(map: &'a ProviderInfoMap, input: &str, account: &str) -> Option<&'a ProviderAccountInfoDto> {
    map.get(input).and_then(|accounts| accounts.get(account))
}

/// The rows to show: the alias rows of a collapsed input are hidden, and the input's own row stays.
pub fn visible_input_rows(rows: &[Rc<InputRow>], collapsed: &HashSet<u16>) -> Vec<Rc<InputRow>> {
    rows.iter()
        .filter(|row| match row.as_ref() {
            InputRow::Alias(_, parent) => !collapsed.contains(&parent.id),
            InputRow::Input(_) => true,
        })
        .cloned()
        .collect()
}

#[component]
pub fn InputTable(props: &InputTableProps) -> Html {
    let translate = use_translation();
    let columns = use_memo((), |()| InputColumn::columns());
    let collapsed = use_state(HashSet::<u16>::new);
    let toggle_collapse = {
        let collapsed = collapsed.clone();
        Callback::from(move |input_id: u16| {
            let mut next = (*collapsed).clone();
            if !next.insert(input_id) {
                next.remove(&input_id);
            }
            collapsed.set(next);
        })
    };
    let collapsed_set = (*collapsed).clone();
    let provider_info_map = use_memo(props.provider_account_info.clone(), |entries| {
        entries.as_deref().map_or_else(ProviderInfoMap::new, |entries| index_provider_info(entries))
    });

    let render_header_cell = make_translated_header_callback(translate.clone(), |index| {
        InputColumn::from_index(index).map(InputColumn::header_label)
    });

    let render_data_cell = {
        let translator = translate.clone();
        let collapsed_set = collapsed_set.clone();
        let toggle_collapse = toggle_collapse.clone();
        let provider_info_map = provider_info_map.clone();
        Callback::<(usize, usize, Rc<InputRow>), Html>::from(move |(_row, col, input): (usize, usize, Rc<InputRow>)| {
            let now_secs = i64::try_from(current_time_secs()).unwrap_or(i64::MAX);
            match &*input {
                InputRow::Input(dto) => {
                    let info = find_provider_info(&provider_info_map, &dto.name, &dto.name);
                    match InputColumn::from_index(col) {
                        Some(InputColumn::Enabled) => html! { <Chip class={ convert_bool_to_chip_style(dto.enabled) }
                        label={if dto.enabled {translator.t("LABEL.ACTIVE")} else { translator.t("LABEL.DISABLED")} }
                         /> },
                        Some(InputColumn::Name) => {
                            let name = if dto.aliases.as_ref().is_none_or(Vec::is_empty) {
                                html! { dto.name.as_ref() }
                            } else {
                                let input_id = dto.id;
                                let is_collapsed = collapsed_set.contains(&input_id);
                                let aliases_label_key =
                                    if is_collapsed { "LABEL.EXPAND_ALIASES" } else { "LABEL.COLLAPSE_ALIASES" };
                                let aliases_label =
                                    translator.t(aliases_label_key).replace("{name}", dto.name.as_ref());
                                let toggle = toggle_collapse.clone();
                                let slots: Vec<_> = dto.account_slots().collect();
                                let enabled_slots = slots.iter().filter(|slot| slot.enabled).count();
                                html! {
                                    <div class="tp__input-table__pool-header">
                                        <IconButton
                                            name="toggle_pool"
                                            icon={if is_collapsed { "ChevronRight" } else { "ChevronDown" }}
                                            hint={aliases_label.clone()}
                                            aria_label={Some(aliases_label)}
                                            aria_expanded={Some(!is_collapsed)}
                                            onclick={Callback::from(move |(_name, event): (String, MouseEvent)| {
                                                event.stop_propagation();
                                                toggle.emit(input_id);
                                            })}
                                        />
                                        <span>{ dto.name.as_ref() }</span>
                                        <Chip class="alias" label={format!("{enabled_slots}/{}", slots.len())} />
                                    </div>
                                }
                            };
                            with_provider_problems(name, &translator, info)
                        }
                        Some(InputColumn::InputType) => html! { <InputTypeView input_type={dto.input_type}/> },
                        Some(InputColumn::Url) => html! { if dto.input_type.is_batch() {
                            <RevealContent preview={html!{dto.url.as_str()}}><BatchInputContentView input={ dto.clone() } /></RevealContent>
                            } else {
                              {dto.url.as_str()}
                            }
                        },
                        Some(InputColumn::Username) => dto.username.as_ref().map_or_else(|| html! {}, |u| html! {u}),
                        Some(InputColumn::Password) => dto
                            .password
                            .as_ref()
                            .map_or_else(|| html! {}, |pwd| html! { <HideContent content={pwd.clone()}></HideContent>}),
                        Some(InputColumn::Persist) => dto.persist.as_ref().map_or_else(|| html! {}, |p| html! {p}),
                        Some(InputColumn::Options) => {
                            html! { <RevealContent preview={ html!{translator.t("LABEL.SETTINGS")}}><InputOptions input={dto.clone()} /></RevealContent> }
                        }
                        Some(InputColumn::Priority) => {
                            html_if!(!dto.input_type.is_staged(), { dto.priority.to_string() })
                        }
                        Some(InputColumn::MaxConnections) => {
                            html_if!(!dto.input_type.is_staged(), {
                                {
                                    render_max_connections_cell(&translator, dto.max_connections, info, now_secs)
                                }
                            })
                        }
                        Some(InputColumn::Method) => html! { dto.method.to_string() },
                        Some(InputColumn::Epg) => html_if!(dto.epg.is_some(),
                                 { <RevealContent preview={ html!{ dto.epg.as_ref().map_or_else(|| html!{}, |e| html! {
                                      <Chip class={if e.smart_match.is_some() {"active"} else { "" }}
                                       label={ if e.smart_match.is_some() {translator.t("LABEL.SMART_EPG")} else { translator.t("LABEL.DEFAULT_EPG")}}
                                       />
                                   })}}>
                                      <EpgConfigView epg={ dto.epg.clone() } />
                                   </RevealContent> }),
                        Some(InputColumn::Headers) => {
                            html! { <RevealContent preview={ html!{ dto.headers.iter().next().map_or_else(String::new, |(key, value)| format!("{key}: {value}")) } }>
                                <InputHeaders headers={dto.headers.clone()} />
                            </RevealContent> }
                        }
                        Some(InputColumn::Provider) => dto
                            .staged
                            .as_ref()
                            .and_then(|staged| staged.for_input.as_ref())
                            .map_or_else(|| html! {}, |provider| html! { provider.as_ref() }),
                        Some(InputColumn::ExpDate) => render_exp_date_cell(&translator, dto.exp_date, info, now_secs),
                        _ => html! {""},
                    }
                }
                InputRow::Alias(alias, dto) => {
                    let info = find_provider_info(&provider_info_map, &dto.name, &alias.name);
                    match InputColumn::from_index(col) {
                        Some(InputColumn::Enabled) => html! {
                            <Chip class={format!("{} tp__input-table__alias", convert_bool_to_chip_style(alias.enabled).map_or("alias", |s| if s == "active" { "alias" } else {"inactive"} )) }
                             label={if alias.enabled {translator.t("LABEL.ALIAS")} else { translator.t("LABEL.DISABLED")} }
                              />
                        },
                        Some(InputColumn::Name) => with_provider_problems(
                            html! { <span class="tp__input-table__alias-name">{ alias.name.as_ref() }</span> },
                            &translator,
                            info,
                        ),
                        Some(InputColumn::Url) => html! { alias.url.as_str() },
                        Some(InputColumn::Username) => alias.username.as_ref().map_or_else(|| html! {}, |u| html! {u}),
                        Some(InputColumn::Password) => alias
                            .password
                            .as_ref()
                            .map_or_else(|| html! {}, |pwd| html! { <HideContent content={pwd.clone()}></HideContent>}),
                        Some(InputColumn::Priority) => html! { alias.priority.to_string() },
                        Some(InputColumn::MaxConnections) => {
                            render_max_connections_cell(&translator, alias.max_connections, info, now_secs)
                        }
                        Some(InputColumn::ExpDate) => render_exp_date_cell(&translator, alias.exp_date, info, now_secs),
                        _ => html! {},
                    }
                }
            }
        })
    };

    let on_sort = Callback::<Option<(usize, SortOrder)>, ()>::from(move |_args| {});

    let table_definition = {
        let columns = columns.clone();
        let render_header_cell_cb = render_header_cell.clone();
        let render_data_cell_cb = render_data_cell.clone();

        let on_sort = on_sort.clone();

        use_memo((props.inputs.clone(), collapsed_set.clone(), provider_info_map), |(inputs, collapsed, _)| {
            let list = visible_input_rows(inputs.as_deref().unwrap_or_default(), collapsed);
            {
                Rc::new(TableDefinition::<InputRow> {
                    table_id: "playlist.inputs".into(),
                    columns: columns.clone(),
                    row_key: Callback::from(|(_, item): (usize, Rc<InputRow>)| match item.as_ref() {
                        InputRow::Input(input) => format!("input:{}", input.id).into(),
                        InputRow::Alias(alias, _) => format!("alias:{}", alias.id).into(),
                    }),
                    items: if list.is_empty() { None } else { Some(Rc::new(list.clone())) },

                    on_sort,
                    render_header_cell: render_header_cell_cb,
                    render_data_cell: render_data_cell_cb,
                })
            }
        })
    };

    html! {
        <div class="tp__input-table">
          {
              html! { <Table::<InputRow> definition={(*table_definition).clone()} /> }
          }
        </div>
    }
}

#[cfg(test)]
#[path = "input_table.test.rs"]
mod tests;
