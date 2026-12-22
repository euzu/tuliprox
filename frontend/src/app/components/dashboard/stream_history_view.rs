use crate::{
    app::{
        components::{
            Country, DateInput, DropDownOption, NoContent, PagedTable, RevealContent, Search, TabItem, TabSet, Table,
            TableDefinition, TextButton, PAGE_SIZES, TP_PAGE_SIZE_KEY,
        },
        context::ConfigContext,
    },
    hooks::use_service_context,
    i18n::use_translation,
    utils::{
        format_bytes, format_duration, format_local_day_boundary_utc, format_ts, get_local_storage_item,
        set_local_storage_item,
    },
};
use futures::join;
use shared::{
    defaults::default_page_size,
    model::{
        PagedResponseDto, QosSnapshotRecordDto, QosSnapshotWindowDto, SearchRequest, StreamHistoryEventType,
        StreamHistoryPageRequestDto, StreamHistoryProviderSummaryDto, StreamHistoryRecordDto, StreamHistorySearchField,
    },
};
use std::rc::Rc;
use wasm_bindgen_futures::spawn_local;
use yew::{prelude::*, use_mut_ref};

crate::app::components::define_table_columns! {
    enum HistoryColumn {
        Time => ("stream_history_time", "LABEL.STREAM_HISTORY_TIME"),
        Event => ("stream_history_event", "LABEL.STREAM_HISTORY_EVENT"),
        Username => ("username", "LABEL.USERNAME"),
        Group => ("group", "LABEL.GROUP"),
        Title => ("title", "LABEL.TITLE"),
        Provider => ("provider", "LABEL.PROVIDER"),
        Duration => ("duration", "LABEL.DURATION"),
        Bytes => ("stream_history_bytes", "LABEL.STREAM_HISTORY_BYTES"),
        FirstByte => ("stream_history_first_byte", "LABEL.STREAM_HISTORY_FIRST_BYTE"),
        UserAgent => ("user_agent", "LABEL.USER_AGENT"),
        Type => ("type", "LABEL.TYPE"),
        Container => ("container", "LABEL.CONTAINER"),
        Reason => ("stream_history_reason", "LABEL.STREAM_HISTORY_REASON"),
        Ip => ("stream_history_ip", "LABEL.STREAM_HISTORY_IP"),
        Country => ("country", "LABEL.COUNTRY"),
    }
}
crate::app::components::define_table_columns! {
    enum ProviderSummaryColumn {
        Provider => ("provider", "LABEL.PROVIDER"),
        Sessions => ("stream_history_sessions", "LABEL.STREAM_HISTORY_SESSIONS"),
        Bytes => ("stream_history_bytes", "LABEL.STREAM_HISTORY_BYTES"),
        Duration => ("duration", "LABEL.DURATION"),
        FirstByte => ("stream_history_first_byte", "LABEL.STREAM_HISTORY_FIRST_BYTE"),
        Disconnects => ("stream_history_disconnects", "LABEL.STREAM_HISTORY_DISCONNECTS"),
    }
}
crate::app::components::define_table_columns! {
    enum QosSummaryColumn {
        Input => ("input", "LABEL.INPUT"),
        Provider => ("provider", "LABEL.PROVIDER"),
        Target => ("target", "LABEL.TARGET"),
        Type => ("type", "LABEL.TYPE"),
        Quality => ("quality", "LABEL.QUALITY"),
        Confidence => ("stream_history_confidence", "LABEL.STREAM_HISTORY_CONFIDENCE"),
        FirstByte => ("stream_history_first_byte", "LABEL.STREAM_HISTORY_FIRST_BYTE"),
        Duration => ("duration", "LABEL.DURATION"),
    }
}
crate::app::components::define_table_columns! {
    enum QosDetailColumn {
        Window => ("stream_history_window", "LABEL.STREAM_HISTORY_WINDOW"),
        Score => ("stream_history_score", "LABEL.STREAM_HISTORY_SCORE"),
        Confidence => ("stream_history_confidence", "LABEL.STREAM_HISTORY_CONFIDENCE"),
        Sessions => ("stream_history_sessions", "LABEL.STREAM_HISTORY_SESSIONS"),
        ConnectFailed => ("stream_history_connect_failed", "LABEL.STREAM_HISTORY_CONNECT_FAILED"),
        RuntimeAborts => ("stream_history_runtime_aborts", "LABEL.STREAM_HISTORY_RUNTIME_ABORTS"),
        FirstByte => ("stream_history_first_byte", "LABEL.STREAM_HISTORY_FIRST_BYTE"),
        Duration => ("duration", "LABEL.DURATION"),
    }
}

const STREAM_HISTORY_TAB_HISTORY: &str = "stream-history";
const STREAM_HISTORY_TAB_QOS: &str = "qos-snapshot";
const STREAM_HISTORY_TAB_SUMMARY: &str = "summary";

fn stream_history_tab_ids() -> [&'static str; 3] {
    [STREAM_HISTORY_TAB_HISTORY, STREAM_HISTORY_TAB_QOS, STREAM_HISTORY_TAB_SUMMARY]
}

#[derive(Clone, PartialEq)]
struct ProviderSummaryRow {
    provider_name: String,
    session_count: u64,
    disconnect_count: u64,
    total_bytes_sent: u64,
    avg_session_duration_secs: Option<u64>,
    avg_first_byte_latency_ms: Option<u64>,
}

#[derive(Clone, PartialEq)]
struct QosSummaryRow {
    stream_identity_key: String,
    input_name: String,
    provider_name: String,
    provider_id: u32,
    target_name: String,
    item_type: String,
    window_24h: QosSnapshotWindowDto,
}

#[derive(Clone, PartialEq)]
struct QosDetailRow {
    window_name: String,
    window: QosSnapshotWindowDto,
}

fn today_start_ts() -> i64 {
    #[cfg(target_arch = "wasm32")]
    let today = {
        let now = js_sys::Date::new_0();
        i32::try_from(now.get_full_year())
            .ok()
            .and_then(|year| chrono::NaiveDate::from_ymd_opt(year, now.get_month() + 1, now.get_date()))
    };
    #[cfg(not(target_arch = "wasm32"))]
    let today = Some(chrono::Utc::now().date_naive());

    today.and_then(|date| date.and_hms_opt(0, 0, 0)).map_or(0, |dt| dt.and_utc().timestamp())
}

fn ts_to_filter_str(ts: i64, end_of_day: bool) -> String { format_local_day_boundary_utc(ts, end_of_day) }

fn optional_record_text_str(value: Option<&str>) -> &str { value.unwrap_or("-") }
fn optional_record_text(value: Option<String>) -> String { value.unwrap_or_else(|| String::from("-")) }

fn search_request_parts(request: &SearchRequest) -> (Option<String>, Option<String>, Option<Vec<String>>) {
    match request {
        SearchRequest::Clear => (None, None, None),
        SearchRequest::Text(text, fields) => (
            Some(text.clone()),
            Some(String::from("text")),
            fields.as_ref().map(|selected| selected.iter().cloned().collect()),
        ),
        SearchRequest::Regexp(pattern, fields) => (
            Some(pattern.clone()),
            Some(String::from("regex")),
            fields.as_ref().map(|selected| selected.iter().cloned().collect()),
        ),
    }
}

fn is_latest_request(latest_request_id: u64, request_id: u64) -> bool { latest_request_id == request_id }

fn qos_snapshot_matches(snapshot: &QosSnapshotRecordDto, filter: &SearchRequest) -> bool {
    match filter {
        SearchRequest::Clear => true,
        SearchRequest::Text(text, _) => {
            let text_lower = text.to_lowercase();
            [
                snapshot.stream_identity_key.as_str(),
                snapshot.input_name.as_str(),
                snapshot.provider_name.as_str(),
                snapshot.item_type.as_str(),
            ]
            .iter()
            .any(|field| field.to_lowercase().contains(&text_lower))
                || snapshot.target_name.to_lowercase().contains(&text_lower)
                || snapshot.provider_id.to_string().contains(&text_lower)
                || snapshot.virtual_id.to_string().contains(&text_lower)
        }
        SearchRequest::Regexp(pattern, _) => {
            if let Ok(re) = shared::model::REGEX_CACHE.get_or_compile(pattern) {
                re.is_match(&snapshot.stream_identity_key)
                    || re.is_match(&snapshot.input_name)
                    || re.is_match(&snapshot.provider_name)
                    || re.is_match(snapshot.item_type.as_str())
                    || re.is_match(&snapshot.target_name)
                    || re.is_match(&snapshot.provider_id.to_string())
                    || re.is_match(&snapshot.virtual_id.to_string())
            } else {
                false
            }
        }
    }
}

fn top_qos_snapshots(
    snapshots: &[QosSnapshotRecordDto],
    filter: &SearchRequest,
    limit: usize,
) -> Vec<QosSnapshotRecordDto> {
    let mut filtered =
        snapshots.iter().filter(|snapshot| qos_snapshot_matches(snapshot, filter)).cloned().collect::<Vec<_>>();
    filtered.sort_by(|left, right| {
        right
            .window_24h
            .score
            .cmp(&left.window_24h.score)
            .then_with(|| right.window_24h.confidence.cmp(&left.window_24h.confidence))
            .then_with(|| left.stream_identity_key.cmp(&right.stream_identity_key))
    });
    filtered.truncate(limit);
    filtered
}

fn maintenance_rejected_label_key(event_type: StreamHistoryEventType) -> Option<&'static str> {
    (event_type == StreamHistoryEventType::MaintenanceRejected).then_some("LABEL.STREAM_HISTORY_MAINTENANCE_REJECTED")
}

fn qos_score_label(score: u8) -> &'static str {
    match score {
        85..=u8::MAX => "strong",
        65..=84 => "good",
        40..=64 => "watch",
        _ => "poor",
    }
}

fn provider_summary_rows(summaries: &[StreamHistoryProviderSummaryDto]) -> Vec<ProviderSummaryRow> {
    summaries
        .iter()
        .map(|summary| ProviderSummaryRow {
            provider_name: summary.provider_name.clone(),
            session_count: summary.session_count,
            disconnect_count: summary.disconnect_count,
            total_bytes_sent: summary.total_bytes_sent,
            avg_session_duration_secs: summary.avg_session_duration_secs,
            avg_first_byte_latency_ms: summary.avg_first_byte_latency_ms,
        })
        .collect()
}

fn qos_summary_rows(snapshots: &[QosSnapshotRecordDto]) -> Vec<QosSummaryRow> {
    snapshots
        .iter()
        .map(|snapshot| QosSummaryRow {
            stream_identity_key: snapshot.stream_identity_key.clone(),
            input_name: snapshot.input_name.clone(),
            provider_name: snapshot.provider_name.clone(),
            provider_id: snapshot.provider_id,
            target_name: snapshot.target_name.clone(),
            item_type: snapshot.item_type.to_string(),
            window_24h: snapshot.window_24h.clone(),
        })
        .collect()
}

fn qos_detail_rows(snapshot: &QosSnapshotRecordDto) -> Vec<QosDetailRow> {
    [("24h", snapshot.window_24h.clone()), ("7d", snapshot.window_7d.clone()), ("30d", snapshot.window_30d.clone())]
        .into_iter()
        .map(|(window_name, window)| QosDetailRow { window_name: window_name.to_string(), window })
        .collect()
}

fn stream_history_table_items(
    response: Option<&PagedResponseDto<StreamHistoryRecordDto>>,
) -> Vec<Rc<StreamHistoryRecordDto>> {
    response.map_or_else(Vec::new, |r| r.items.iter().cloned().map(Rc::new).collect())
}

pub const fn should_fetch_stream_history(active: bool, stream_history_enabled: bool, has_loaded: bool) -> bool {
    active && stream_history_enabled && !has_loaded
}

pub const fn should_fetch_qos_snapshots(stream_history_enabled: bool, qos_aggregation_enabled: bool) -> bool {
    stream_history_enabled && qos_aggregation_enabled
}

#[derive(Properties, Clone, PartialEq, Debug)]
pub struct StreamHistoryViewProps {
    #[prop_or(true)]
    pub active: bool,
}

#[component]
pub fn StreamHistoryView(props: &StreamHistoryViewProps) -> Html {
    let services = use_service_context();
    let config_ctx = use_context::<ConfigContext>();
    let (stream_history_enabled, qos_aggregation_enabled) = config_ctx
        .as_ref()
        .and_then(|ctx| ctx.config.as_ref())
        .map_or((false, false), |cfg| (cfg.is_stream_history_enabled(), cfg.is_qos_aggregation_enabled()));

    let translate = use_translation();
    let qos_detail_columns = use_memo((), |()| QosDetailColumn::columns());
    let qos_summary_columns = use_memo((), |()| QosSummaryColumn::columns());
    let provider_columns = use_memo((), |()| ProviderSummaryColumn::columns());
    let history_columns = use_memo((), |()| HistoryColumn::columns());
    let from_date = use_state(|| Some(today_start_ts()));
    let to_date = use_state(|| Some(today_start_ts()));
    let paged_response = use_state(|| None::<PagedResponseDto<StreamHistoryRecordDto>>);
    let page = use_state(|| 1u32);
    let page_size = use_state(|| {
        get_local_storage_item(TP_PAGE_SIZE_KEY)
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|size| PAGE_SIZES.contains(size))
            .unwrap_or_else(default_page_size)
    });
    let summaries = use_state(Vec::<StreamHistoryProviderSummaryDto>::new);
    let qos_snapshots = use_state(Vec::<QosSnapshotRecordDto>::new);
    let selected_qos_snapshot = use_state(|| None::<QosSnapshotRecordDto>);
    let search_filter = use_state(|| SearchRequest::Clear);
    let loading = use_state(|| false);
    let request_id = use_mut_ref(|| 0u64);
    let has_loaded = use_mut_ref(|| false);
    let search_options: Rc<Vec<DropDownOption>> = {
        let translate = translate.clone();
        use_memo(translate, move |translate| {
            // Ids come from the shared enum so backend parsing can never drift.
            let label_key = |field: StreamHistorySearchField| match field {
                StreamHistorySearchField::EventTsUtc => "LABEL.STREAM_HISTORY_TIME",
                StreamHistorySearchField::EventType => "LABEL.STREAM_HISTORY_EVENT",
                StreamHistorySearchField::Title => "LABEL.TITLE",
                StreamHistorySearchField::Group => "LABEL.GROUP",
                StreamHistorySearchField::ApiUsername => "LABEL.USERNAME",
                StreamHistorySearchField::ProviderName => "LABEL.PROVIDER",
                StreamHistorySearchField::ProviderId => "LABEL.PROVIDER_ID",
                StreamHistorySearchField::BytesSent => "LABEL.STREAM_HISTORY_BYTES",
                StreamHistorySearchField::FirstByteLatencyMs => "LABEL.STREAM_HISTORY_FIRST_BYTE",
                StreamHistorySearchField::UserAgent => "LABEL.USER_AGENT",
                StreamHistorySearchField::ItemType => "LABEL.TYPE",
                StreamHistorySearchField::Container => "LABEL.CONTAINER",
                StreamHistorySearchField::DisconnectReason => "LABEL.STREAM_HISTORY_REASON",
                StreamHistorySearchField::SourceAddr => "LABEL.STREAM_HISTORY_IP",
                StreamHistorySearchField::Country => "LABEL.COUNTRY",
                StreamHistorySearchField::Cluster => "LABEL.CLUSTER",
            };
            use strum::IntoEnumIterator;
            StreamHistorySearchField::iter()
                .map(|field| DropDownOption::new(field.as_ref(), html! { translate.t(label_key(field)) }, false))
                .collect::<Vec<_>>()
        })
    };

    let handle_from_change = {
        let from_date = from_date.clone();
        Callback::from(move |ts: Option<i64>| from_date.set(ts))
    };

    let handle_to_change = {
        let to_date = to_date.clone();
        Callback::from(move |ts: Option<i64>| to_date.set(ts))
    };

    let fetch_history_page: Rc<dyn Fn(u32, u16, SearchRequest)> = {
        let services = services.clone();
        let from_date = from_date.clone();
        let to_date = to_date.clone();
        let paged_response = paged_response.clone();
        let loading = loading.clone();
        let request_id = request_id.clone();
        Rc::new(move |requested_page: u32, requested_page_size: u16, request: SearchRequest| {
            if !stream_history_enabled {
                return;
            }
            let services = services.clone();
            let paged_response = paged_response.clone();
            let loading = loading.clone();
            let request_id = request_id.clone();
            let from_str = (*from_date).map(|ts| ts_to_filter_str(ts, false));
            let to_str = (*to_date).map(|ts| ts_to_filter_str(ts, true));
            let (search_text, search_mode, search_fields) = search_request_parts(&request);
            let next_request_id = {
                let mut current = request_id.borrow_mut();
                *current = current.saturating_add(1);
                *current
            };
            loading.set(true);
            spawn_local(async move {
                let result = services
                    .stream_history
                    .get_history_page(StreamHistoryPageRequestDto {
                        from: from_str,
                        to: to_str,
                        page: requested_page,
                        page_size: requested_page_size,
                        search: search_text,
                        search_mode,
                        search_fields,
                    })
                    .await;
                if is_latest_request(*request_id.borrow(), next_request_id) {
                    match result {
                        Ok(Some(response)) => paged_response.set(Some(response)),
                        Ok(None) | Err(_) => paged_response.set(None),
                    }
                    loading.set(false);
                }
            });
        })
    };

    let handle_load = {
        let services = services.clone();
        let from_date = from_date.clone();
        let to_date = to_date.clone();
        let paged_response = paged_response.clone();
        let summaries = summaries.clone();
        let qos_snapshots = qos_snapshots.clone();
        let selected_qos_snapshot = selected_qos_snapshot.clone();
        let loading = loading.clone();
        let request_id = request_id.clone();
        let page = page.clone();
        let page_size = page_size.clone();
        let search_filter = search_filter.clone();
        Callback::from(move |_: String| {
            if !stream_history_enabled {
                return;
            }
            let services = services.clone();
            let paged_response = paged_response.clone();
            let summaries = summaries.clone();
            let qos_snapshots = qos_snapshots.clone();
            let selected_qos_snapshot = selected_qos_snapshot.clone();
            let loading = loading.clone();
            let request_id = request_id.clone();
            let from_str = (*from_date).map(|ts| ts_to_filter_str(ts, false));
            let to_str = (*to_date).map(|ts| ts_to_filter_str(ts, true));
            let next_request_id = {
                let mut current = request_id.borrow_mut();
                *current = current.saturating_add(1);
                *current
            };
            let requested_page_size = *page_size;
            let active_search = (*search_filter).clone();
            let (search_text, search_mode, search_fields) = search_request_parts(&active_search);
            page.set(1);
            loading.set(true);
            let query_qos = should_fetch_qos_snapshots(stream_history_enabled, qos_aggregation_enabled);
            spawn_local(async move {
                let qos_future = async {
                    if query_qos {
                        services.stream_history.get_qos_snapshots().await
                    } else {
                        Ok(Some(Vec::new()))
                    }
                };
                let (history_result, summary_result, qos_result) = join!(
                    services.stream_history.get_history_page(StreamHistoryPageRequestDto {
                        from: from_str.clone(),
                        to: to_str.clone(),
                        page: 1,
                        page_size: requested_page_size,
                        search: search_text,
                        search_mode,
                        search_fields,
                    }),
                    services.stream_history.get_summary(from_str.as_deref(), to_str.as_deref()),
                    qos_future
                );
                if is_latest_request(*request_id.borrow(), next_request_id) {
                    match history_result {
                        Ok(Some(resp)) => paged_response.set(Some(resp)),
                        Ok(None) | Err(_) => paged_response.set(None),
                    }
                    match summary_result {
                        Ok(Some(items)) => summaries.set(items),
                        Ok(None) | Err(_) => summaries.set(Vec::new()),
                    }
                    if let Ok(Some(items)) = qos_result {
                        selected_qos_snapshot.set(None);
                        qos_snapshots.set(items);
                    } else {
                        selected_qos_snapshot.set(None);
                        qos_snapshots.set(Vec::new());
                    }
                    loading.set(false);
                }
            });
        })
    };

    // Lazy load on first activation when enabled
    {
        let handle_load = handle_load.clone();
        let has_loaded = has_loaded.clone();
        let active = props.active;
        use_effect_with((active, stream_history_enabled), move |(active, enabled)| {
            if should_fetch_stream_history(*active, *enabled, *has_loaded.borrow()) {
                *has_loaded.borrow_mut() = true;
                handle_load.emit(String::new());
            }
            || ()
        });
    }

    let handle_page_change = {
        let page = page.clone();
        let page_size = page_size.clone();
        let search_filter = search_filter.clone();
        let fetch_history_page = fetch_history_page.clone();
        Callback::from(move |new_page: u32| {
            page.set(new_page);
            fetch_history_page(new_page, *page_size, (*search_filter).clone());
        })
    };

    let handle_page_size_change = {
        let page = page.clone();
        let page_size = page_size.clone();
        let search_filter = search_filter.clone();
        let fetch_history_page = fetch_history_page.clone();
        Callback::from(move |new_size: u16| {
            page.set(1);
            page_size.set(new_size);
            set_local_storage_item(TP_PAGE_SIZE_KEY, &new_size.to_string());
            fetch_history_page(1, new_size, (*search_filter).clone());
        })
    };

    let handle_search = {
        let search_filter = search_filter.clone();
        let page = page.clone();
        let page_size = page_size.clone();
        let fetch_history_page = fetch_history_page.clone();
        Callback::from(move |req: SearchRequest| {
            search_filter.set(req.clone());
            page.set(1);
            fetch_history_page(1, *page_size, req);
        })
    };

    let table_items: Rc<Vec<Rc<StreamHistoryRecordDto>>> =
        use_memo((*paged_response).clone(), |resp| stream_history_table_items(resp.as_ref()));

    let visible_qos_snapshots: Rc<Vec<QosSnapshotRecordDto>> =
        use_memo(((*qos_snapshots).clone(), (*search_filter).clone()), |(snapshots, filter)| {
            top_qos_snapshots(snapshots, filter, 8)
        });
    let summary_rows: Rc<Vec<Rc<ProviderSummaryRow>>> =
        use_memo((*summaries).clone(), |items| provider_summary_rows(items).into_iter().map(Rc::new).collect());
    let qos_summary_rows_list: Rc<Vec<Rc<QosSummaryRow>>> =
        use_memo((*visible_qos_snapshots).clone(), |items| qos_summary_rows(items).into_iter().map(Rc::new).collect());
    let qos_detail_rows_list: Rc<Vec<Rc<QosDetailRow>>> = use_memo((*selected_qos_snapshot).clone(), |snapshot| {
        snapshot.as_ref().map_or_else(Vec::new, |item| qos_detail_rows(item).into_iter().map(Rc::new).collect())
    });

    let handle_qos_select = {
        let services = services.clone();
        let selected_qos_snapshot = selected_qos_snapshot.clone();
        Callback::from(move |stream_identity_key: String| {
            if !should_fetch_qos_snapshots(stream_history_enabled, qos_aggregation_enabled) {
                return;
            }
            let services = services.clone();
            let selected_qos_snapshot = selected_qos_snapshot.clone();
            spawn_local(async move {
                match services.stream_history.get_qos_snapshot_detail(&stream_identity_key).await {
                    Ok(Some(snapshot)) => selected_qos_snapshot.set(Some(snapshot)),
                    Ok(None) | Err(_) => selected_qos_snapshot.set(None),
                }
            });
        })
    };

    let table_def: Rc<TableDefinition<StreamHistoryRecordDto>> = use_memo(
        (table_items.clone(), translate.clone()),
        move |(items, translate)| {
            let translate = translate.clone();
            let translate_for_cells = translate.clone();
            TableDefinition {
                table_id: "stream_history.records".into(),
                columns: history_columns.clone(),
                row_key: Callback::from(|(_, item): (usize, Rc<_>)| format!("{:p}", Rc::as_ptr(&item)).into()),
                items: Some(items.clone()),

                on_sort: Callback::noop(),
                render_header_cell: Callback::from(move |col: usize| {
                    let label = HistoryColumn::from_index(col)
                        .map_or_else(String::new, |column| translate.t(column.header_label()));
                    html! { <span>{label}</span> }
                }),
                render_data_cell: Callback::from(
                    move |(_, col, record): (usize, usize, Rc<StreamHistoryRecordDto>)| match HistoryColumn::from_index(
                        col,
                    ) {
                        Some(HistoryColumn::Time) => {
                            html! { <span class="tp__stream-history__cell--time">{format_ts(record.event_ts_utc)}</span> }
                        }
                        Some(HistoryColumn::Event) => {
                            let is_connect = record.event_type == StreamHistoryEventType::Connect;
                            let badge_class = if is_connect {
                                "tp__stream-history__badge tp__stream-history__badge--connect"
                            } else {
                                "tp__stream-history__badge tp__stream-history__badge--disconnect"
                            };
                            let label = maintenance_rejected_label_key(record.event_type)
                                .map_or_else(|| record.event_type.to_string(), |key| translate_for_cells.t(key));
                            html! { <span class={badge_class}>{label}</span> }
                        }
                        Some(HistoryColumn::Username) => {
                            html! { <span>{record.api_username.as_deref().unwrap_or("-")}</span> }
                        }
                        Some(HistoryColumn::Group) => {
                            html! { <span class="tp__stream-history__cell--title">{record.group.as_deref().unwrap_or("-")}</span> }
                        }
                        Some(HistoryColumn::Title) => {
                            html! { <span class="tp__stream-history__cell--title">{record.title.as_deref().unwrap_or("-")}</span> }
                        }
                        Some(HistoryColumn::Provider) => html! {
                            <span>
                                {
                                    match (record.provider_name.as_deref(), record.provider_id) {
                                        (Some(name), Some(id)) => format!("{name} (#{id})"),
                                        (Some(name), None) => name.to_string(),
                                        (None, Some(id)) => format!("#{id}"),
                                        (None, None) => String::from("-"),
                                    }
                                }
                            </span>
                        },
                        Some(HistoryColumn::Duration) => html! {
                            <span class="tp__stream-history__cell--mono">
                                {record.session_duration.map(format_duration).unwrap_or_default()}
                            </span>
                        },
                        Some(HistoryColumn::Bytes) => html! {
                            <span class="tp__stream-history__cell--mono">
                                {record.bytes_sent.map(format_bytes).unwrap_or_default()}
                            </span>
                        },
                        Some(HistoryColumn::FirstByte) => html! {
                            <span class="tp__stream-history__cell--mono">
                                {record.first_byte_latency_ms.map(|v| v.to_string()).unwrap_or_default()}
                            </span>
                        },
                        Some(HistoryColumn::UserAgent) => html! {
                            <span class="tp__stream-history__cell--title">
                            <RevealContent preview={record.user_agent.as_deref().map(|ua| html! {ua})}>{record.user_agent.as_deref()}</RevealContent>
                            </span>
                        },
                        Some(HistoryColumn::Type) => html! {
                            <span>
                                {optional_record_text(record.item_type.as_ref().map(ToString::to_string))}
                            </span>
                        },
                        Some(HistoryColumn::Container) => html! {
                            <span>
                                {optional_record_text_str(record.container.as_deref())}
                            </span>
                        },
                        Some(HistoryColumn::Reason) => html! {
                            <span>
                                {
                                    match maintenance_rejected_label_key(record.event_type) {
                                        Some(key) => translate_for_cells.t(key),
                                        None => record
                                            .disconnect_reason
                                            .as_ref()
                                            .map_or_else(|| String::from("-"), ToString::to_string)
                                            .replace('_', " "),
                                    }
                                }
                            </span>
                        },
                        Some(HistoryColumn::Ip) => html! {
                            <span class="tp__stream-history__cell--ip">
                                {record.source_addr.as_deref().unwrap_or("-")}
                            </span>
                        },
                        Some(HistoryColumn::Country) => html! {
                            <span class="tp__stream-history__cell--country">
                                <Country country_code={record.country.clone()} />
                            </span>
                        },
                        _ => html! {},
                    },
                ),
            }
        },
    );
    let summary_table_def: Rc<TableDefinition<ProviderSummaryRow>> = use_memo(
        (summary_rows.clone(), translate.clone()),
        move |(rows, translate)| {
            let translate = translate.clone();
            TableDefinition {
                table_id: "stream_history.providers".into(),
                columns: provider_columns.clone(),
                row_key: Callback::from(|(_, item): (usize, Rc<ProviderSummaryRow>)| item.provider_name.clone().into()),
                items: Some(rows.clone()),

                on_sort: Callback::noop(),
                render_header_cell: Callback::from(move |col: usize| {
                    let label = ProviderSummaryColumn::from_index(col)
                        .map_or_else(String::new, |column| translate.t(column.header_label()));
                    html! { <span>{label}</span> }
                }),
                render_data_cell: Callback::from(|(_, col, row): (usize, usize, Rc<ProviderSummaryRow>)| {
                    match ProviderSummaryColumn::from_index(col) {
                        Some(ProviderSummaryColumn::Provider) => html! { <span>{row.provider_name.clone()}</span> },
                        Some(ProviderSummaryColumn::Sessions) => html! { <span>{row.session_count}</span> },
                        Some(ProviderSummaryColumn::Bytes) => {
                            html! { <span>{format_bytes(row.total_bytes_sent)}</span> }
                        }
                        Some(ProviderSummaryColumn::Duration) => {
                            html! { <span>{row.avg_session_duration_secs.map(format_duration).unwrap_or_default()}</span> }
                        }
                        Some(ProviderSummaryColumn::FirstByte) => {
                            html! { <span>{row.avg_first_byte_latency_ms.map(|v| format!("{v} ms")).unwrap_or_default()}</span> }
                        }
                        Some(ProviderSummaryColumn::Disconnects) => html! { <span>{row.disconnect_count}</span> },
                        _ => html! {},
                    }
                }),
            }
        },
    );
    let handle_qos_select_for_table = handle_qos_select.clone();
    let qos_summary_table_def: Rc<TableDefinition<QosSummaryRow>> = use_memo(
        (qos_summary_rows_list.clone(), translate.clone()),
        move |(rows, translate)| {
            let translate = translate.clone();
            let handle_qos_select = handle_qos_select_for_table.clone();
            TableDefinition {
                table_id: "stream_history.qos_summary".into(),
                columns: qos_summary_columns.clone(),
                row_key: Callback::from(|(_, item): (usize, Rc<QosSummaryRow>)| {
                    item.stream_identity_key.clone().into()
                }),
                items: Some(rows.clone()),

                on_sort: Callback::noop(),
                render_header_cell: Callback::from(move |col: usize| {
                    let label = QosSummaryColumn::from_index(col)
                        .map_or_else(String::new, |column| translate.t(column.header_label()));
                    html! { <span>{label}</span> }
                }),
                render_data_cell: Callback::from(move |(_, col, row): (usize, usize, Rc<QosSummaryRow>)| {
                    match QosSummaryColumn::from_index(col) {
                        Some(QosSummaryColumn::Input) => html! {
                            <button
                                type="button"
                                class="tp__text-button"
                                onclick={{
                                    let handle_qos_select = handle_qos_select.clone();
                                    let stream_identity_key = row.stream_identity_key.clone();
                                    Callback::from(move |_| handle_qos_select.emit(stream_identity_key.clone()))
                                }}>
                                {row.input_name.clone()}
                            </button>
                        },
                        Some(QosSummaryColumn::Provider) => {
                            html! { <span>{format!("{} (#{})", row.provider_name, row.provider_id)}</span> }
                        }
                        Some(QosSummaryColumn::Target) => html! { <span>{row.target_name.clone()}</span> },
                        Some(QosSummaryColumn::Type) => html! { <span>{row.item_type.clone()}</span> },
                        Some(QosSummaryColumn::Quality) => {
                            html! { <span>{format!("{} ({})", row.window_24h.score, qos_score_label(row.window_24h.score))}</span> }
                        }
                        Some(QosSummaryColumn::Confidence) => {
                            html! { <span>{format!("{}%", row.window_24h.confidence)}</span> }
                        }
                        Some(QosSummaryColumn::FirstByte) => {
                            html! { <span>{row.window_24h.avg_first_byte_latency_ms.map(|v| format!("{v} ms")).unwrap_or_default()}</span> }
                        }
                        Some(QosSummaryColumn::Duration) => {
                            html! { <span>{row.window_24h.avg_session_duration_secs.map(format_duration).unwrap_or_default()}</span> }
                        }
                        _ => html! {},
                    }
                }),
            }
        },
    );
    let qos_detail_table_def: Rc<TableDefinition<QosDetailRow>> = use_memo(
        (qos_detail_rows_list.clone(), translate.clone()),
        move |(rows, translate)| {
            let translate = translate.clone();
            TableDefinition {
                table_id: "stream_history.qos_details".into(),
                columns: qos_detail_columns.clone(),
                row_key: Callback::from(|(_, item): (usize, Rc<QosDetailRow>)| item.window_name.clone().into()),
                items: Some(rows.clone()),

                on_sort: Callback::noop(),
                render_header_cell: Callback::from(move |col: usize| {
                    let label = QosDetailColumn::from_index(col)
                        .map_or_else(String::new, |column| translate.t(column.header_label()));
                    html! { <span>{label}</span> }
                }),
                render_data_cell: Callback::from(|(_, col, row): (usize, usize, Rc<QosDetailRow>)| {
                    match QosDetailColumn::from_index(col) {
                        Some(QosDetailColumn::Window) => html! { <span>{row.window_name.clone()}</span> },
                        Some(QosDetailColumn::Score) => {
                            html! { <span>{format!("{} ({})", row.window.score, qos_score_label(row.window.score))}</span> }
                        }
                        Some(QosDetailColumn::Confidence) => {
                            html! { <span>{format!("{}%", row.window.confidence)}</span> }
                        }
                        Some(QosDetailColumn::Sessions) => html! { <span>{row.window.connect_count}</span> },
                        Some(QosDetailColumn::ConnectFailed) => {
                            html! { <span>{row.window.connect_failed_count}</span> }
                        }
                        Some(QosDetailColumn::RuntimeAborts) => html! { <span>{row.window.runtime_abort_count}</span> },
                        Some(QosDetailColumn::FirstByte) => {
                            html! { <span>{row.window.avg_first_byte_latency_ms.map(|v| format!("{v} ms")).unwrap_or_default()}</span> }
                        }
                        Some(QosDetailColumn::Duration) => {
                            html! { <span>{row.window.avg_session_duration_secs.map(format_duration).unwrap_or_default()}</span> }
                        }
                        _ => html! {},
                    }
                }),
            }
        },
    );

    let history_content = if let Some(ref resp) = *paged_response {
        html! {
            <PagedTable::<StreamHistoryRecordDto>
                definition={table_def.clone()}
                page={resp.page}
                page_size={resp.page_size}
                total_items={resp.total_items}
                total_pages={resp.total_pages}
                has_prev={resp.has_prev}
                has_next={resp.has_next}
                on_page_change={handle_page_change.clone()}
                on_page_size_change={handle_page_size_change.clone()}
            />
        }
    } else {
        html! { <Table::<StreamHistoryRecordDto> definition={table_def.clone()} /> }
    };

    let qos_content = html! {
        <>
            <Table::<QosSummaryRow> definition={qos_summary_table_def.clone()} />
            if (*selected_qos_snapshot).is_some() {
                <div class="tp__stream-history__summary">
                    <h2>{translate.t("LABEL.STREAM_HISTORY_QOS_DETAIL")}</h2>
                    <Table::<QosDetailRow> definition={qos_detail_table_def.clone()} />
                </div>
            }
        </>
    };

    let tab_ids = stream_history_tab_ids();
    let tabs = Rc::new(vec![
        TabItem {
            id: tab_ids[0].to_string(),
            title: translate.t("LABEL.STREAM_HISTORY"),
            icon: "Playlist".to_string(),
            children: history_content,
            active_class: None,
            inactive_class: None,
            badge: None,
        },
        TabItem {
            id: tab_ids[1].to_string(),
            title: translate.t("LABEL.STREAM_HISTORY_QOS"),
            icon: "Status".to_string(),
            children: qos_content,
            active_class: None,
            inactive_class: None,
            badge: None,
        },
        TabItem {
            id: tab_ids[2].to_string(),
            title: translate.t("LABEL.STREAM_HISTORY_SUMMARY"),
            icon: "Stats".to_string(),
            children: html! { <Table::<ProviderSummaryRow> definition={summary_table_def.clone()} /> },
            active_class: None,
            inactive_class: None,
            badge: None,
        },
    ]);

    if !stream_history_enabled {
        return html! {
            <div class="tp__stream-history">
                <div class="tp__stream-history__header">
                    <h1>{translate.t("LABEL.STREAM_HISTORY")}</h1>
                </div>
                <div class="tp__stream-history__body">
                    <NoContent text={translate.t("LABEL.STREAM_HISTORY_DISABLED_HINT")} />
                </div>
            </div>
        };
    }

    html! {
        <div class="tp__stream-history">
            <div class="tp__stream-history__header">
                <h1>{translate.t("LABEL.STREAM_HISTORY")}</h1>
            </div>
            <div class="tp__stream-history__toolbar">
                <div class="tp__stream-history__date-range">
                    <DateInput
                        name="from"
                        field_id={Some("STREAM_HISTORY.FROM".to_string())}
                        label={Some(translate.t("LABEL.STREAM_HISTORY_FROM"))}
                        value={*from_date}
                        on_change={Some(handle_from_change)}
                    />
                    <DateInput
                        name="to"
                        field_id={Some("STREAM_HISTORY.TO".to_string())}
                        label={Some(translate.t("LABEL.STREAM_HISTORY_TO"))}
                        value={*to_date}
                        on_change={Some(handle_to_change)}
                    />
                    <TextButton
                        name="load"
                        title={translate.t("LABEL.STREAM_HISTORY_LOAD")}
                        class="primary"
                        onclick={handle_load}
                    />
                </div>
                <Search onsearch={Some(handle_search)} min_length={1} options={Some(search_options)} />
                if *loading {
                    <div class="tp__stream-history__loading tp__stream-history__loading--inline">
                        <span>{translate.t("LABEL.STREAM_HISTORY_LOADING")}</span>
                    </div>
                }
            </div>
            <div class="tp__stream-history__body">
                <TabSet tabs={tabs} class="tp__stream-history__tabset" />
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_latest_request, maintenance_rejected_label_key, optional_record_text_str, provider_summary_rows,
        qos_detail_rows, qos_score_label, stream_history_tab_ids, stream_history_table_items, top_qos_snapshots,
    };
    use shared::model::{
        PagedResponseDto, PlaylistItemType, QosSnapshotRecordDto, QosSnapshotWindowDto, SearchRequest,
        StreamHistoryEventType, StreamHistoryProviderSummaryDto, StreamHistoryRecordDto,
    };

    fn make_record(session_id: u64) -> StreamHistoryRecordDto {
        StreamHistoryRecordDto {
            event_type: StreamHistoryEventType::Connect,
            event_ts_utc: 1_700_000_000,
            partition_day_utc: "2026-05-06".to_string(),
            session_id,
            source_addr: None,
            api_username: None,
            provider_name: None,
            input_name: None,
            virtual_id: Some(1),
            item_type: Some(PlaylistItemType::Live),
            title: Some(format!("stream-{session_id}")),
            group: None,
            country: None,
            user_agent: None,
            shared: None,
            provider_id: None,
            cluster: None,
            container: None,
            video_codec: None,
            audio_codec: None,
            resolution: None,
            failure_stage: None,
            connect_failure_reason: None,
            disconnect_reason: None,
            session_duration: None,
            bytes_sent: None,
            first_byte_latency_ms: None,
            previous_session_id: None,
            target_name: None,
        }
    }

    fn empty_window() -> QosSnapshotWindowDto {
        QosSnapshotWindowDto {
            connect_count: 0,
            connect_failed_count: 0,
            runtime_abort_count: 0,
            provider_closed_count: 0,
            avg_first_byte_latency_ms: None,
            avg_session_duration_secs: None,
            last_success_ts: None,
            last_failure_ts: None,
            score: 0,
            confidence: 0,
            ..Default::default()
        }
    }

    fn make_snapshot(
        stream_identity_key: &str,
        provider_name: &str,
        score: u8,
        confidence: u8,
    ) -> QosSnapshotRecordDto {
        QosSnapshotRecordDto {
            stream_identity_key: stream_identity_key.to_string(),
            input_name: "input-a".to_string(),
            target_name: "target-a".to_string(),
            provider_name: provider_name.to_string(),
            provider_id: 10,
            virtual_id: 99,
            item_type: PlaylistItemType::Live,
            updated_at: None,
            last_event_at: None,
            window_24h: QosSnapshotWindowDto { score, confidence, ..empty_window() },
            window_7d: empty_window(),
            window_30d: empty_window(),
            daily_buckets: Default::default(),
        }
    }

    #[test]
    fn top_qos_snapshots_orders_by_score_then_confidence() {
        let snapshots = vec![
            make_snapshot("stream-a", "provider-a", 81, 55),
            make_snapshot("stream-b", "provider-b", 81, 80),
            make_snapshot("stream-c", "provider-c", 60, 90),
        ];

        let ranked = top_qos_snapshots(&snapshots, &SearchRequest::Clear, 2);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].stream_identity_key, "stream-b");
        assert_eq!(ranked[1].stream_identity_key, "stream-a");
    }

    #[test]
    fn qos_detail_rows_expand_into_fixed_window_order() {
        let snapshot = QosSnapshotRecordDto {
            stream_identity_key: "stream-a".to_string(),
            input_name: "input-a".to_string(),
            target_name: "target-a".to_string(),
            provider_name: "provider-a".to_string(),
            provider_id: 10,
            virtual_id: 99,
            item_type: PlaylistItemType::Live,
            updated_at: None,
            last_event_at: None,
            window_24h: QosSnapshotWindowDto { score: 90, ..empty_window() },
            window_7d: QosSnapshotWindowDto { score: 70, ..empty_window() },
            window_30d: QosSnapshotWindowDto { score: 50, ..empty_window() },
            daily_buckets: Default::default(),
        };

        let rows = qos_detail_rows(&snapshot);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].window_name, "24h");
        assert_eq!(rows[0].window.score, 90);
        assert_eq!(rows[1].window_name, "7d");
        assert_eq!(rows[1].window.score, 70);
        assert_eq!(rows[2].window_name, "30d");
        assert_eq!(rows[2].window.score, 50);
    }

    #[test]
    fn provider_summary_rows_preserve_summary_values() {
        let summaries = vec![StreamHistoryProviderSummaryDto {
            provider_name: "provider-a".to_string(),
            session_count: 4,
            disconnect_count: 1,
            total_bytes_sent: 2_048,
            avg_session_duration_secs: Some(120),
            avg_first_byte_latency_ms: Some(240),
        }];

        let rows = provider_summary_rows(&summaries);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].provider_name, "provider-a");
        assert_eq!(rows[0].session_count, 4);
        assert_eq!(rows[0].disconnect_count, 1);
        assert_eq!(rows[0].total_bytes_sent, 2_048);
    }

    #[test]
    fn qos_score_label_maps_ranges_to_expected_bands() {
        assert_eq!(qos_score_label(90), "strong");
        assert_eq!(qos_score_label(70), "good");
        assert_eq!(qos_score_label(50), "watch");
        assert_eq!(qos_score_label(10), "poor");
    }

    #[test]
    fn maintenance_rejected_event_uses_translated_label_key() {
        assert_eq!(
            maintenance_rejected_label_key(StreamHistoryEventType::MaintenanceRejected),
            Some("LABEL.STREAM_HISTORY_MAINTENANCE_REJECTED")
        );
        assert_eq!(maintenance_rejected_label_key(StreamHistoryEventType::ConnectFailed), None);
        assert_eq!(maintenance_rejected_label_key(StreamHistoryEventType::Connect), None);
        assert_eq!(maintenance_rejected_label_key(StreamHistoryEventType::Disconnect), None);
        assert_eq!(maintenance_rejected_label_key(StreamHistoryEventType::Failure), None);
    }

    #[test]
    fn optional_record_text_preserves_value_or_dash_fallback() {
        assert_eq!(optional_record_text_str(Some("Lavf53.32.100")), "Lavf53.32.100");
        assert_eq!(optional_record_text_str(Some("live")), "live");
        assert_eq!(optional_record_text_str(None), "-");
    }

    #[test]
    fn request_token_accepts_only_current_response() {
        assert!(is_latest_request(7, 7));
        assert!(!is_latest_request(8, 7));
    }

    #[test]
    fn stream_history_table_items_come_from_current_paged_response_items() {
        let response = PagedResponseDto::new(vec![make_record(10), make_record(11)], 1, 50, 519);

        let rows = stream_history_table_items(Some(&response));

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].session_id, 10);
        assert_eq!(rows[1].session_id, 11);
    }

    #[test]
    fn stream_history_tabs_are_ordered_for_query_first_workflow() {
        assert_eq!(stream_history_tab_ids(), ["stream-history", "qos-snapshot", "summary"]);
    }

    #[test]
    fn should_fetch_stream_history_checks_active_enabled_and_loaded() {
        assert!(super::should_fetch_stream_history(true, true, false));
        assert!(!super::should_fetch_stream_history(false, true, false));
        assert!(!super::should_fetch_stream_history(true, false, false));
        assert!(!super::should_fetch_stream_history(true, true, true));
        assert!(!super::should_fetch_stream_history(false, false, false));
    }

    #[test]
    fn should_fetch_qos_snapshots_requires_both_stream_history_and_qos() {
        assert!(super::should_fetch_qos_snapshots(true, true));
        assert!(!super::should_fetch_qos_snapshots(true, false));
        assert!(!super::should_fetch_qos_snapshots(false, true));
        assert!(!super::should_fetch_qos_snapshots(false, false));
    }

    #[test]
    fn stream_history_view_props_tracks_active() {
        let props = super::StreamHistoryViewProps { active: false };
        assert!(!props.active);
    }
}
