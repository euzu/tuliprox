use crate::{
    app::components::{
        provider_capacity::{build_connection_rows, format_provider_value, ConnectionRow, ConnectionRowKind, Signal},
        Card, ConfigContext, NoContent, StatusContext, Table, TableDefinition,
    },
    i18n::use_translation,
};
use std::rc::Rc;
use yew::prelude::*;

crate::app::components::define_table_columns! {
    enum ConnectionColumn {
        Name => ("name", "LABEL.NAME"),
        Connections => ("connections", "LABEL.CONNECTIONS"),
        Status => ("status", "LABEL.STATUS"),
    }
}

fn signal_suffix(signal: Signal) -> &'static str {
    match signal {
        Signal::Ok => "--ok",
        Signal::Warn => "--warn",
        Signal::Bad => "--bad",
    }
}

fn level_label_key(signal: Signal) -> &'static str {
    match signal {
        Signal::Ok => "LABEL.OK",
        Signal::Warn => "LABEL.WARNING",
        Signal::Bad => "LABEL.FULL",
    }
}

#[component]
pub fn ProviderConnections() -> Html {
    let translate = use_translation();
    let config_ctx = use_context::<ConfigContext>();
    let status_ctx = use_context::<StatusContext>();
    let config = config_ctx.as_ref().and_then(|ctx| ctx.config.clone());
    let status = status_ctx.as_ref().and_then(|ctx| ctx.status.clone());
    let has_status = status.is_some();
    let has_config = config.is_some();

    let rows = {
        let config_dep = config.clone();
        let status_dep = status.clone();
        use_memo((config_dep, status_dep), |(config, status)| {
            let now_secs = i64::try_from(shared::utils::current_time_secs()).unwrap_or(i64::MAX);
            let live = status.as_ref().and_then(|status| status.active_provider_connections.as_ref());
            Rc::new(
                build_connection_rows(config.as_deref(), live, now_secs).into_iter().map(Rc::new).collect::<Vec<_>>(),
            )
        })
    };
    let columns = use_memo((), |()| ConnectionColumn::columns());
    let table_def: Rc<TableDefinition<ConnectionRow>> = {
        let columns = columns.clone();
        let translate = translate.clone();
        use_memo(((*rows).clone(), translate.clone(), has_config), move |(rows, translate, has_config)| {
            let has_config = *has_config;
            let translate = translate.clone();
            TableDefinition {
                table_id: "streams.connections".into(),
                columns: columns.clone(),
                row_key: Callback::from(|(index, row): (usize, Rc<ConnectionRow>)| {
                    format!("{}:{}:{index}", row.kind as u8, row.name).into()
                }),
                items: Some(rows.clone()),
                on_sort: Callback::noop(),
                render_header_cell: {
                    let translate = translate.clone();
                    Callback::from(move |col: usize| {
                        let label = ConnectionColumn::from_index(col)
                            .map_or_else(String::new, |column| translate.t(column.header_label()));
                        html! { <span>{ label }</span> }
                    })
                },
                render_data_cell: Callback::from(move |(_, col, row): (usize, usize, Rc<ConnectionRow>)| {
                    match ConnectionColumn::from_index(col) {
                        Some(ConnectionColumn::Name) => {
                            let class = match row.kind {
                                ConnectionRowKind::Input => {
                                    "tp__provider-connections__name tp__provider-connections__name--input"
                                }
                                ConnectionRowKind::Account => {
                                    "tp__provider-connections__name tp__provider-connections__name--account"
                                }
                                ConnectionRowKind::UnknownAccount => {
                                    "tp__provider-connections__name tp__provider-connections__name--unknown"
                                }
                            };
                            html! { <span class={class}>{ row.name.to_string() }</span> }
                        }
                        Some(ConnectionColumn::Connections) => {
                            let ratio = match row.max {
                                Some(limit) if limit > 0 => (row.current as f64 / f64::from(limit)).clamp(0.0, 1.0),
                                _ => 0.0,
                            };
                            let value = if has_config {
                                format_provider_value(row.current, row.max)
                            } else {
                                row.current.to_string()
                            };
                            html! {
                                <span class="tp__provider-connections__value">
                                    if row.max.is_some() {
                                        <progress
                                            class={classes!(
                                                "tp__provider-connections__bar",
                                                format!("tp__provider-connections__bar{}", signal_suffix(row.signal))
                                            )}
                                            aria-hidden="true"
                                            max="1"
                                            value={ratio.to_string()}
                                        />
                                    }
                                    <bdi dir="ltr">{ value }</bdi>
                                </span>
                            }
                        }
                        Some(ConnectionColumn::Status) => {
                            let mut markers: Vec<String> = Vec::new();
                            if row.disabled_input {
                                markers.push(translate.t("LABEL.DISABLED_INPUT"));
                            }
                            if row.account_disabled {
                                markers.push(translate.t("LABEL.DISABLED"));
                            }
                            if row.expired {
                                markers.push(translate.t("LABEL.EXPIRED"));
                            }
                            if has_config && row.kind == ConnectionRowKind::UnknownAccount {
                                markers.push(translate.t("LABEL.UNKNOWN"));
                            }
                            html! {
                                <span class="tp__provider-connections__status">
                                    // An account without capacity has no load to judge, its marker says why.
                                    if row.max.is_some() {
                                        <span class="tp__provider-connections__level">
                                            <span
                                                class={classes!(
                                                    "tp__provider-connections__signal",
                                                    format!(
                                                        "tp__provider-connections__signal{}",
                                                        signal_suffix(row.signal)
                                                    )
                                                )}
                                                aria-hidden="true"
                                            />
                                            { translate.t(level_label_key(row.signal)) }
                                        </span>
                                    }
                                    { for markers.into_iter().map(|marker| {
                                        html! { <span class="tp__provider-connections__marker">{ marker }</span> }
                                    }) }
                                </span>
                            }
                        }
                        _ => html! {},
                    }
                }),
            }
        })
    };

    if !has_status {
        return html! {
            <Card>
                <div class="tp__provider-connections__loading"><span>{ translate.t("LABEL.LOADING") }</span></div>
            </Card>
        };
    }
    if rows.is_empty() {
        return html! { <NoContent text={translate.t("LABEL.NO_CONTENT")} /> };
    }
    html! {
        <Card>
            <Table::<ConnectionRow> definition={table_def.clone()} />
        </Card>
    }
}
