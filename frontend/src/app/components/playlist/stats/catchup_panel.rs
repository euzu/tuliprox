use crate::{
    app::components::{
        make_translated_header_callback,
        playlist::stats::{bar_row::BarRow, kpi_card::KpiCard},
        Card, NoContent, Table, TableDefinition,
    },
    i18n::use_translation,
    model::{format_days_tenths, format_number, percent, t_fmt},
};
use shared::model::{CatchupGroupAnalytics, GroupCount, TargetAnalyticsDto};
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

#[derive(Clone, PartialEq, Properties)]
pub struct CatchupPanelProps {
    pub analytics: Rc<TargetAnalyticsDto>,
    pub on_export_catchup_csv: Callback<()>,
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

    if catchup.channels == 0 {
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
        </Card>
    }
}
