use crate::{
    app::components::{
        make_translated_header_callback,
        playlist::stats::{bar_row::BarRow, kpi_card::KpiCard},
        Card, NoContent, Table, TableDefinition, TextButton,
    },
    i18n::use_translation,
    model::{format_days_tenths, format_number, percent, t_fmt},
};
use shared::model::{CatchupGroupAnalytics, CatchupOutputAnalytics, GroupCount, TargetAnalyticsDto};
use std::rc::Rc;
use yew::prelude::*;

crate::app::components::define_table_columns! {
    enum CatchupGroupColumn {
        Group => ("group", "LABEL.GROUP") { can_hide: false },
        Live => ("live", "LABEL.LIVE"),
        Catchup => ("catchup", "LABEL.PLAYLIST_STATS_CATCHUP_CHANNELS"),
        Share => ("share", "LABEL.PLAYLIST_STATS_CATCHUP_SHARE_HEADER"),
        MaxDays => ("max_days", "LABEL.PLAYLIST_STATS_CATCHUP_MAX_DAYS"),
        WithEpg => ("with_epg", "LABEL.PLAYLIST_STATS_CATCHUP_WITH_EPG"),
    }
}

const DASH: &str = "—";

crate::app::components::define_table_columns! {
    enum CatchupOutputColumn {
        Output => ("output", "LABEL.PLAYLIST_STATS_CATCHUP_OUTPUT_HEADER") { can_hide: false },
        Status => ("status", "LABEL.PLAYLIST_STATS_CATCHUP_OUTPUT_STATUS_HEADER"),
        Carried => ("carried", "LABEL.PLAYLIST_STATS_CATCHUP_OUTPUT_CARRIED_HEADER"),
        Dropped => ("dropped", "LABEL.PLAYLIST_STATS_CATCHUP_OUTPUT_DROPPED_HEADER"),
    }
}

#[derive(Clone, PartialEq, Properties)]
pub struct CatchupPanelProps {
    pub analytics: Rc<TargetAnalyticsDto>,
    pub on_export_catchup_csv: Callback<()>,
    pub on_export_catchup_loss_csv: Callback<()>,
}

fn count_meta(translate: &impl crate::model::Translator, count: usize, total: usize) -> Html {
    let pct = percent(count, total).map_or_else(|| DASH.to_string(), |p| format!("{p:.1}"));
    let count_str = format_number(count);
    html! { { t_fmt(translate, "LABEL.PLAYLIST_STATS_CATCHUP_DEPTH_META", &[("count", &count_str), ("percent", &pct)]) } }
}

fn group_count_rows(translate: &crate::i18n::YewI18n, counts: &[GroupCount], total: usize) -> Vec<Html> {
    counts
        .iter()
        .map(|gc| {
            html! {
                <BarRow
                    label={gc.name.clone()}
                    meta={count_meta(translate, gc.count, total)}
                    percent={percent(gc.count, total)}
                    color_var="--playlist-stats-catchup-color"
                />
            }
        })
        .collect()
}

#[derive(Clone, PartialEq, Properties)]
struct CatchupGroupsTableProps {
    analytics: Rc<TargetAnalyticsDto>,
}

#[component]
fn CatchupGroupsTable(props: &CatchupGroupsTableProps) -> Html {
    let translate = use_translation();
    let render_header_cell = make_translated_header_callback(translate.clone(), |index| {
        CatchupGroupColumn::from_index(index).map(CatchupGroupColumn::header_label)
    });
    let definition = use_memo((Rc::clone(&props.analytics), translate), move |(analytics, _)| {
        let groups = analytics.catchup.iter().flat_map(|catchup| catchup.groups.iter().cloned().map(Rc::new)).collect();
        Rc::new(TableDefinition::<CatchupGroupAnalytics> {
            table_id: "playlist.stats.catchup.groups".into(),
            columns: Rc::new(CatchupGroupColumn::columns()),
            row_key: Callback::from(|(_, item): (usize, Rc<CatchupGroupAnalytics>)| item.name.clone().into()),
            items: Some(Rc::new(groups)),
            on_sort: Callback::noop(),
            render_header_cell,
            render_data_cell: Callback::from(|(_, col, group): (usize, usize, Rc<CatchupGroupAnalytics>)| {
                group_cell(col, &group)
            }),
        })
    });
    html! { <Table<CatchupGroupAnalytics> definition={(*definition).clone()} /> }
}

fn group_cell(col: usize, group: &CatchupGroupAnalytics) -> Html {
    let text = match CatchupGroupColumn::from_index(col) {
        Some(CatchupGroupColumn::Group) => return html! { <span>{&group.name}</span> },
        Some(CatchupGroupColumn::Live) => format_number(group.live_channels),
        Some(CatchupGroupColumn::Catchup) => format_number(group.catchup_channels),
        Some(CatchupGroupColumn::Share) => percent(group.catchup_channels, group.live_channels)
            .map_or_else(|| DASH.to_string(), |pct| format!("{pct:.1}%")),
        Some(CatchupGroupColumn::MaxDays) => group.max_days.map_or_else(|| DASH.to_string(), |d| d.to_string()),
        Some(CatchupGroupColumn::WithEpg) => format_number(group.catchup_with_epg),
        None => return Html::default(),
    };
    html! { <span class="tp__playlist-stats__table-number">{text}</span> }
}

#[derive(Clone, PartialEq, Properties)]
struct CatchupOutputsTableProps {
    analytics: Rc<TargetAnalyticsDto>,
}

#[component]
fn CatchupOutputsTable(props: &CatchupOutputsTableProps) -> Html {
    let translate = use_translation();
    let render_header_cell = make_translated_header_callback(translate.clone(), |index| {
        CatchupOutputColumn::from_index(index).map(CatchupOutputColumn::header_label)
    });
    let definition = use_memo((Rc::clone(&props.analytics), translate.clone()), move |(analytics, translate)| {
        let outputs =
            analytics.catchup.iter().flat_map(|catchup| catchup.outputs.iter().cloned().map(Rc::new)).collect();
        let translate_cell = translate.clone();
        Rc::new(TableDefinition::<CatchupOutputAnalytics> {
            table_id: "playlist.stats.catchup.outputs".into(),
            columns: Rc::new(CatchupOutputColumn::columns()),
            row_key: Callback::from(|(index, item): (usize, Rc<CatchupOutputAnalytics>)| {
                format!("{index}-{}", item.output).into()
            }),
            items: Some(Rc::new(outputs)),
            on_sort: Callback::noop(),
            render_header_cell,
            render_data_cell: Callback::from(move |(_, col, output): (usize, usize, Rc<CatchupOutputAnalytics>)| {
                output_cell(col, &output, &translate_cell)
            }),
        })
    });
    html! { <Table<CatchupOutputAnalytics> definition={(*definition).clone()} /> }
}

fn output_cell(col: usize, output: &CatchupOutputAnalytics, translate: &crate::i18n::YewI18n) -> Html {
    match CatchupOutputColumn::from_index(col) {
        Some(CatchupOutputColumn::Output) => html! { <span>{output.output.to_string()}</span> },
        Some(CatchupOutputColumn::Status) => {
            let key = if output.status == "supported" {
                "LABEL.PLAYLIST_STATS_CATCHUP_OUTPUT_SUPPORTED"
            } else {
                "LABEL.PLAYLIST_STATS_CATCHUP_OUTPUT_NOT_SUPPORTED"
            };
            html! { <span>{translate.t(key)}</span> }
        }
        Some(CatchupOutputColumn::Carried) => {
            html! { <span class="tp__playlist-stats__table-number">{format_number(output.carried)}</span> }
        }
        Some(CatchupOutputColumn::Dropped) => {
            html! { <span class="tp__playlist-stats__table-number">{format_number(output.dropped)}</span> }
        }
        None => Html::default(),
    }
}

fn loss_reason_label(translate: &crate::i18n::YewI18n, key: &str) -> String {
    let label_key = match key {
        "filter:removed_by_filter" => "LABEL.PLAYLIST_STATS_CATCHUP_LOSS_REASON_FILTER",
        "mapping:removed_by_mapping" | "after_epg_mapping:removed_by_mapping" => {
            "LABEL.PLAYLIST_STATS_CATCHUP_LOSS_REASON_MAPPING_REMOVED"
        }
        "mapping:catchup_removed_by_mapping" | "after_epg_mapping:catchup_removed_by_mapping" => {
            "LABEL.PLAYLIST_STATS_CATCHUP_LOSS_REASON_MAPPING_CATCHUP"
        }
        "duplicate:duplicate" => "LABEL.PLAYLIST_STATS_CATCHUP_LOSS_REASON_DUPLICATE",
        "bouquet:bouquet_rejected" => "LABEL.PLAYLIST_STATS_CATCHUP_LOSS_REASON_BOUQUET",
        "hidden:hidden_override" => "LABEL.PLAYLIST_STATS_CATCHUP_LOSS_REASON_HIDDEN",
        "override:catchup_removed_by_override" => "LABEL.PLAYLIST_STATS_CATCHUP_LOSS_REASON_OVERRIDE",
        "plugin:removed_by_plugin" => "LABEL.PLAYLIST_STATS_CATCHUP_LOSS_REASON_PLUGIN",
        "persist_filter:removed_by_persist_filter" => "LABEL.PLAYLIST_STATS_CATCHUP_LOSS_REASON_PERSIST_FILTER",
        _ => return key.to_string(),
    };
    translate.t(label_key)
}

#[component]
pub fn CatchupPanel(props: &CatchupPanelProps) -> Html {
    let translate = use_translation();
    let Some(catchup) = props.analytics.catchup.as_ref() else {
        // Snapshots from before catch-up counters existed: the section stays hidden.
        return Html::default();
    };

    let header = html! {
        <div class="tp__playlist-stats__panel-card-header">
            <h2>{translate.t("LABEL.PLAYLIST_STATS_CATCHUP_TITLE")}</h2>
            <span>{translate.t("LABEL.PLAYLIST_STATS_CATCHUP_SUBTITLE")}</span>
        </div>
    };

    let on_loss_export = {
        let cb = props.on_export_catchup_loss_csv.clone();
        Callback::from(move |_: String| cb.emit(()))
    };
    let loss_section = if catchup.loss_input > 0 || (catchup.channels > 0 && !catchup.outputs.is_empty()) {
        let mut stages = [
            ("LABEL.PLAYLIST_STATS_CATCHUP_LOSS_AFTER_FILTER", catchup.loss_after_filter),
            ("LABEL.PLAYLIST_STATS_CATCHUP_LOSS_AFTER_MAPPING", catchup.loss_after_mapping),
        ];
        // The processing order can map first, and the later stage has fewer channels left.
        stages.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        let funnel_rows = [
            ("LABEL.PLAYLIST_STATS_CATCHUP_LOSS_INPUT", catchup.loss_input),
            stages[0],
            stages[1],
            // Not `catchup.channels`: that also has favourite copies and catch-up a mapping added.
            (
                "LABEL.PLAYLIST_STATS_CATCHUP_LOSS_PUBLISHED",
                catchup.loss_input.saturating_sub(catchup.loss_total + catchup.loss_merged_failover),
            ),
        ];
        html! {
            <>
                if catchup.loss_input > 0 {
                    <div class="tp__playlist-stats__live-groups">
                        <span class="tp__playlist-stats__live-groups-title">
                            {translate.t("LABEL.PLAYLIST_STATS_CATCHUP_LOSS_TITLE")}
                        </span>
                        <span class="tp__playlist-stats__hint">
                            {translate.t("LABEL.PLAYLIST_STATS_CATCHUP_LOSS_SUBTITLE")}
                        </span>
                        <div class="tp__playlist-stats__bar-section">
                        { for funnel_rows.iter().map(|(key, count)| {
                            html! {
                                <BarRow
                                    label={translate.t(key)}
                                    meta={count_meta(&translate, *count, catchup.loss_input)}
                                    percent={percent(*count, catchup.loss_input)}
                                    color_var="--playlist-stats-catchup-color"
                                />
                            }
                        })}
                        </div>
                        if catchup.loss_merged_failover > 0 {
                            <span class="tp__playlist-stats__hint">
                                { t_fmt(&translate, "LABEL.PLAYLIST_STATS_CATCHUP_LOSS_MERGED", &[("count", &catchup.loss_merged_failover.to_string())]) }
                            </span>
                        }
                    </div>
                    <div class="tp__playlist-stats__live-groups">
                        if !catchup.loss_by_reason.is_empty() {
                            <span class="tp__playlist-stats__live-groups-title">
                                {translate.t("LABEL.PLAYLIST_STATS_CATCHUP_LOSS_REASON_TITLE")}
                            </span>
                            <div class="tp__playlist-stats__bar-section">
                            { for catchup.loss_by_reason.iter().map(|gc| {
                                html! {
                                    <BarRow
                                        label={loss_reason_label(&translate, &gc.name)}
                                        meta={count_meta(&translate, gc.count, catchup.loss_input)}
                                        percent={percent(gc.count, catchup.loss_input)}
                                        color_var="--playlist-stats-warn-color"
                                    />
                                }
                            })}
                            </div>
                        } else if catchup.loss_total == 0 {
                            <span class="tp__playlist-stats__hint">
                                {translate.t("LABEL.PLAYLIST_STATS_CATCHUP_LOSS_NONE")}
                            </span>
                        }
                        if catchup.loss_total > 0 {
                            <div class="tp__playlist-stats__actions">
                                <TextButton
                                    name="playlist_stats_catchup_loss_export"
                                    icon="Download"
                                    title={translate.t("LABEL.PLAYLIST_STATS_EXPORT_CATCHUP_LOSS_CSV")}
                                    onclick={on_loss_export}
                                />
                            </div>
                        }
                        if catchup.loss_truncated > 0 {
                            <span class="tp__playlist-stats__hint">
                                { t_fmt(&translate, "LABEL.PLAYLIST_STATS_CATCHUP_LOSS_TRUNCATED", &[("count", &catchup.loss_truncated.to_string())]) }
                            </span>
                        }
                    </div>
                }
                if !catchup.outputs.is_empty() {
                    <div class="tp__playlist-stats__live-groups">
                        <span class="tp__playlist-stats__live-groups-title">
                            {translate.t("LABEL.PLAYLIST_STATS_CATCHUP_OUTPUTS_TITLE")}
                        </span>
                        <CatchupOutputsTable analytics={Rc::clone(&props.analytics)} />
                    </div>
                }
            </>
        }
    } else {
        Html::default()
    };

    if catchup.channels == 0 && catchup.loss_input == 0 {
        return html! {
            <Card class="tp__playlist-stats__panel-card">
                {header}
                <NoContent
                    text={translate.t("LABEL.PLAYLIST_STATS_CATCHUP_EMPTY")}
                    hint={translate.t("LABEL.PLAYLIST_STATS_CATCHUP_EMPTY_HINT")}
                />
            </Card>
        };
    }

    if catchup.channels == 0 {
        return html! {
            <Card class="tp__playlist-stats__panel-card">
                {header}
                {loss_section}
            </Card>
        };
    }

    let live_count = props.analytics.live.count;
    let share_subtext = percent(catchup.channels, live_count).map(|pct| {
        let pct_str = format!("{pct:.1}");
        t_fmt(&translate, "LABEL.PLAYLIST_STATS_CATCHUP_SHARE_OF_LIVE", &[("percent", &pct_str)])
    });
    let median_subtext = catchup.median_days_tenths.map(|median| {
        let median_str = format_days_tenths(median);
        t_fmt(&translate, "LABEL.PLAYLIST_STATS_CATCHUP_MEDIAN_VALUE", &[("days", &median_str)])
    });
    let known_depth = catchup.days_1 + catchup.days_2_3 + catchup.days_4_6 + catchup.days_7 + catchup.days_8_plus;
    let known_str = format_number(known_depth);
    let known_subtext = t_fmt(&translate, "LABEL.PLAYLIST_STATS_CATCHUP_KNOWN_DEPTH", &[("count", &known_str)]);

    let kpi_channels = html! {
        <KpiCard
            label={translate.t("LABEL.PLAYLIST_STATS_CATCHUP_CHANNELS")}
            value={format_number(catchup.channels)}
            subtext={share_subtext}
            color_var="--playlist-stats-catchup-color"
        />
    };
    let kpi_avg = html! {
        <KpiCard
            label={translate.t("LABEL.PLAYLIST_STATS_CATCHUP_AVG_DAYS")}
            value={catchup.avg_days_tenths.map_or_else(|| DASH.to_string(), format_days_tenths)}
            subtext={median_subtext}
            color_var="--playlist-stats-catchup-color"
        />
    };
    let kpi_longest = html! {
        <KpiCard
            label={translate.t("LABEL.PLAYLIST_STATS_CATCHUP_LONGEST")}
            value={catchup.max_days.map_or_else(|| DASH.to_string(), |d| d.to_string())}
            subtext={Some(known_subtext)}
            color_var="--playlist-stats-catchup-color"
        />
    };
    let kpi_without_epg = html! {
        <KpiCard
            label={translate.t("LABEL.PLAYLIST_STATS_CATCHUP_WITHOUT_EPG")}
            value={format_number(catchup.without_epg)}
            color_var="--playlist-stats-warn-color"
        />
    };

    let on_export = {
        let cb = props.on_export_catchup_csv.clone();
        Callback::from(move |_| cb.emit(()))
    };

    let depth_rows: Vec<(&str, usize)> = vec![
        ("LABEL.PLAYLIST_STATS_CATCHUP_DEPTH_1", catchup.days_1),
        ("LABEL.PLAYLIST_STATS_CATCHUP_DEPTH_2_3", catchup.days_2_3),
        ("LABEL.PLAYLIST_STATS_CATCHUP_DEPTH_4_6", catchup.days_4_6),
        ("LABEL.PLAYLIST_STATS_CATCHUP_DEPTH_7", catchup.days_7),
        ("LABEL.PLAYLIST_STATS_CATCHUP_DEPTH_8_PLUS", catchup.days_8_plus),
    ];

    html! {
        <Card class="tp__playlist-stats__panel-card">
            {header}
            <div class="tp__playlist-stats__kpis">
                {kpi_channels}
                {kpi_avg}
                {kpi_longest}
                {kpi_without_epg}
            </div>
            if catchup.without_epg > 0 {
                <button type="button" class="tp__playlist-stats__export-btn" onclick={on_export}>
                    {translate.t("LABEL.PLAYLIST_STATS_EXPORT_CATCHUP_WITHOUT_EPG_CSV")}
                </button>
            }
            <div class="tp__playlist-stats__live-groups">
                <span class="tp__playlist-stats__live-groups-title">
                    {translate.t("LABEL.PLAYLIST_STATS_CATCHUP_DEPTH_TITLE")}
                </span>
                <div class="tp__playlist-stats__bar-section">
                { for depth_rows.iter().map(|(key, count)| {
                    html! {
                        <BarRow
                            label={translate.t(key)}
                            meta={count_meta(&translate, *count, catchup.channels)}
                            percent={percent(*count, catchup.channels)}
                            color_var="--playlist-stats-catchup-color"
                        />
                    }
                })}
                if catchup.unknown_depth > 0 {
                    <BarRow
                        label={translate.t("LABEL.PLAYLIST_STATS_CATCHUP_DEPTH_UNKNOWN")}
                        meta={count_meta(&translate, catchup.unknown_depth, catchup.channels)}
                        percent={percent(catchup.unknown_depth, catchup.channels)}
                        color_var="--playlist-stats-catchup-color"
                    />
                }
                </div>
            </div>
            if !catchup.by_type.is_empty() {
                <div class="tp__playlist-stats__live-groups">
                    <span class="tp__playlist-stats__live-groups-title">
                        {translate.t("LABEL.PLAYLIST_STATS_CATCHUP_BY_TYPE")}
                    </span>
                    <div class="tp__playlist-stats__bar-section">
                    { for group_count_rows(&translate, &catchup.by_type, catchup.channels) }
                    </div>
                </div>
            }
            if !catchup.by_input.is_empty() {
                <div class="tp__playlist-stats__live-groups">
                    <span class="tp__playlist-stats__live-groups-title">
                        {translate.t("LABEL.PLAYLIST_STATS_CATCHUP_BY_INPUT")}
                    </span>
                    <div class="tp__playlist-stats__bar-section">
                    { for group_count_rows(&translate, &catchup.by_input, catchup.channels) }
                    </div>
                </div>
            }
            if !catchup.groups.is_empty() {
                <div class="tp__playlist-stats__live-groups">
                    <span class="tp__playlist-stats__live-groups-title">
                        {translate.t("LABEL.PLAYLIST_STATS_CATCHUP_GROUPS_TITLE")}
                    </span>
                    <CatchupGroupsTable analytics={Rc::clone(&props.analytics)} />
                    if catchup.groups_omitted > 0 {
                        <span class="tp__playlist-stats__live-groups-title">
                            { t_fmt(&translate, "LABEL.PLAYLIST_STATS_CATCHUP_GROUPS_OMITTED", &[("count", &catchup.groups_omitted.to_string())]) }
                        </span>
                    }
                </div>
            }
            {loss_section}
        </Card>
    }
}
