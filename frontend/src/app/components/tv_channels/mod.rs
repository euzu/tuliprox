use crate::{
    app::{
        components::{
            input::Input, menu_item::MenuItem, popup_menu::PopupMenu, source_editor::TvChannelDialog, Card,
            ContentDialog, DropDownOption, DropDownSelection, IconButton, NoContent, Select, Table, TableColumn,
            TableColumnLabel, TableDefinition,
        },
        context::ConfigContext,
    },
    hooks::{use_clipboard_copy, use_service_context},
    i18n::{use_translation, YewI18n},
    model::{DialogAction, DialogActions, DialogResult, EventMessage},
    utils::format_duration,
};
use chrono::{DateTime, FixedOffset, Utc};
use gloo_timers::callback::Interval;
use shared::model::{
    permission::Permission, ConfigType, SourcesConfigDto, TvChannelDto, TvChannelGuidePageDto, TvChannelPreviewUrlsDto,
    TvChannelRuntimeState, TvChannelStatusDto, TvPlayoutItemKindDto,
};
use std::rc::Rc;
use web_sys::Element;
use yew::prelude::*;

const STATUS_POLL_INTERVAL_MS: u32 = 5_000;
const GUIDE_PAGE_LIMIT: usize = 20;

#[derive(Clone, PartialEq, Eq)]
struct PreviewModalState {
    channel_name: String,
    urls: TvChannelPreviewUrlsDto,
}

#[derive(Clone, PartialEq)]
struct EditChannelTarget {
    input_name: String,
    original_channel_name: String,
    directories: Vec<String>,
    channel: TvChannelDto,
    siblings: Vec<TvChannelDto>,
}

#[derive(Properties, PartialEq, Clone)]
pub struct TvChannelsViewProps {
    #[prop_or(true)]
    pub active: bool,
}

pub fn state_label_key(state: TvChannelRuntimeState) -> &'static str {
    match state {
        TvChannelRuntimeState::Idle => "LABEL.TV_CHANNEL_STATE_IDLE",
        TvChannelRuntimeState::Starting => "LABEL.TV_CHANNEL_STATE_STARTING",
        TvChannelRuntimeState::Running => "LABEL.TV_CHANNEL_STATE_RUNNING",
        TvChannelRuntimeState::Error => "LABEL.TV_CHANNEL_STATE_ERROR",
    }
}

pub fn state_badge_modifier(state: TvChannelRuntimeState) -> &'static str {
    match state {
        TvChannelRuntimeState::Idle => "idle",
        TvChannelRuntimeState::Starting => "starting",
        TvChannelRuntimeState::Running => "running",
        TvChannelRuntimeState::Error => "error",
    }
}

pub fn playout_kind_label_key(kind: TvPlayoutItemKindDto) -> &'static str {
    match kind {
        TvPlayoutItemKindDto::Scheduled => "LABEL.TV_CHANNEL_KIND_SCHEDULED",
        TvPlayoutItemKindDto::Filler => "LABEL.TV_CHANNEL_KIND_FILLER",
        TvPlayoutItemKindDto::Slate => "LABEL.TV_CHANNEL_KIND_SLATE",
    }
}

pub fn progress_percent(elapsed_ms: u64, duration_ms: u64) -> f64 {
    if duration_ms == 0 {
        return 0.0;
    }
    let ratio = (elapsed_ms.min(duration_ms) as f64 / duration_ms as f64) * 100.0;
    ratio.clamp(0.0, 100.0)
}

pub fn format_ms_hms(ms: u64) -> String { format_duration(ms / 1_000) }

pub fn guide_page_bounds(offset: usize, count: usize, total: usize) -> Option<(usize, usize)> {
    if count == 0 || total == 0 {
        return None;
    }
    let start = offset.saturating_add(1).min(total);
    let end = offset.saturating_add(count).min(total);
    Some((start, end))
}

pub fn can_prev_page(offset: usize) -> bool { offset > 0 }

pub fn can_next_page(offset: usize, count: usize, total: usize) -> bool {
    count > 0 && offset.saturating_add(count) < total
}

/// The channel with this id in the current list. Popup actions
/// resolve through the id because the 5s poll replaces the list
/// (and its row order) under an open popup.
pub fn channel_by_id<'a>(channels: &'a [TvChannelStatusDto], id: &str) -> Option<&'a TvChannelStatusDto> {
    channels.iter().find(|channel| channel.id == id)
}

/// Whether a captured fetch generation is still the latest one.
fn generation_is_current(held: u64, current: u64) -> bool { held == current }

/// The next guide revision from the shared counter. A state
/// handle captured by an effect or an async task can hold a
/// stale snapshot, so the counter cell owns the sequence and
/// every bump reads it fresh.
fn next_guide_revision_value(counter: &mut u32) -> u32 {
    *counter = counter.wrapping_add(1);
    *counter
}

fn bump_guide_revision(counter: &Rc<std::cell::RefCell<u32>>, revision: &UseStateHandle<u32>) {
    revision.set(next_guide_revision_value(&mut counter.borrow_mut()));
}

/// Whether an active guide without a selected channel must
/// clear its loading flag: an in-flight fetch for the channel
/// that just disappeared skips its completion, so nothing else
/// resets the flag.
fn guide_loading_should_clear(active: bool, has_channel: bool) -> bool { active && !has_channel }

/// Whether a `canPlayType` answer means the browser plays HLS
/// natively (Safari). Everywhere else a bare `<video src>` to an
/// m3u8 fails, so the preview shows the URLs only.
fn can_play_hls(can_play_result: &str) -> bool { !can_play_result.is_empty() }

fn browser_supports_hls() -> bool {
    use wasm_bindgen::JsCast;
    let Some(element) =
        web_sys::window().and_then(|win| win.document()).and_then(|doc| doc.create_element("video").ok())
    else {
        return false;
    };
    let Ok(can_play) = js_sys::Reflect::get(&element, &wasm_bindgen::JsValue::from_str("canPlayType")) else {
        return false;
    };
    let Ok(can_play_fn) = can_play.dyn_into::<js_sys::Function>() else {
        return false;
    };
    let Ok(result) = can_play_fn.call1(&element, &wasm_bindgen::JsValue::from_str("application/vnd.apple.mpegurl"))
    else {
        return false;
    };
    can_play_hls(result.as_string().as_deref().unwrap_or(""))
}

#[cfg(test)]
pub fn format_time_window_utc_offset(start_utc_ms: u64, stop_utc_ms: u64, offset_secs: i32) -> String {
    format_time_window_with_offset(start_utc_ms, stop_utc_ms, |_| offset_secs)
}

fn format_time_window_with_offset(start_utc_ms: u64, stop_utc_ms: u64, offset_for_secs: impl Fn(i64) -> i32) -> String {
    let fmt = |utc_ms: u64| -> String {
        let secs = i64::try_from(utc_ms / 1_000).unwrap_or(0);
        let offset = offset_for_secs(secs);
        let Some(tz) = FixedOffset::east_opt(offset).or_else(|| FixedOffset::east_opt(0)) else {
            return "--:--".to_string();
        };
        DateTime::<Utc>::from_timestamp(secs, 0)
            .map(|dt| dt.with_timezone(&tz).format("%H:%M").to_string())
            .unwrap_or_else(|| "--:--".to_string())
    };
    format!("{} - {}", fmt(start_utc_ms), fmt(stop_utc_ms))
}

fn format_guide_item_time(start_utc_ms: u64, stop_utc_ms: u64) -> String {
    format_time_window_with_offset(start_utc_ms, stop_utc_ms, |secs| {
        DateTime::<Utc>::from_timestamp(secs, 0)
            .map_or(0, |dt| dt.with_timezone(&chrono::Local).offset().local_minus_utc())
    })
}

fn select_guide_channel_state(
    selected_channel_id: &mut Option<String>,
    guide_offset: &mut usize,
    revision_counter: &mut u32,
    channel_id: &str,
) -> u32 {
    *selected_channel_id = Some(channel_id.to_string());
    *guide_offset = 0;
    next_guide_revision_value(revision_counter)
}

fn prepare_channel_save_sources(
    sources: Option<&SourcesConfigDto>,
    input_name: &str,
    original_channel_name: &str,
    updated: TvChannelDto,
) -> Result<SourcesConfigDto, &'static str> {
    let Some(sources) = sources else {
        return Err("MESSAGES.SAVE.SOURCES_CONFIG.FAIL");
    };
    let mut next_sources = sources.clone();
    if !apply_channel_update(&mut next_sources, input_name, original_channel_name, updated) {
        return Err("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION");
    }
    Ok(next_sources)
}

fn apply_channel_save_prepare_result(
    result: Result<SourcesConfigDto, &'static str>,
    _edit_target: &mut Option<EditChannelTarget>,
) -> Result<SourcesConfigDto, &'static str> {
    result
}

pub fn find_edit_target(
    sources: &SourcesConfigDto,
    input_name: &str,
    channel_name: &str,
) -> Option<(Vec<String>, TvChannelDto, Vec<TvChannelDto>)> {
    let input =
        sources.inputs.iter().find(|input| input.input_type.is_tv_channel() && input.name.as_ref() == input_name)?;
    let channels = input.channels.as_ref()?;
    let target = channels.iter().find(|ch| ch.name.as_ref() == channel_name)?.clone();
    let siblings = channels.iter().filter(|ch| ch.name.as_ref() != channel_name).cloned().collect();
    Some((input.directories.clone(), target, siblings))
}

pub fn apply_channel_update(
    sources: &mut SourcesConfigDto,
    input_name: &str,
    original_channel_name: &str,
    updated: TvChannelDto,
) -> bool {
    let Some(input) =
        sources.inputs.iter_mut().find(|input| input.input_type.is_tv_channel() && input.name.as_ref() == input_name)
    else {
        return false;
    };
    let Some(channels) = input.channels.as_mut() else {
        return false;
    };
    let Some(slot) = channels.iter_mut().find(|ch| ch.name.as_ref() == original_channel_name) else {
        return false;
    };
    *slot = updated;
    true
}

fn absolute_preview_url(path: &str) -> String {
    if !path.starts_with('/') {
        return path.to_string();
    }
    web_sys::window()
        .and_then(|win| win.location().origin().ok())
        .map_or_else(|| path.to_string(), |origin| format!("{origin}{path}"))
}

#[component]
pub fn TvChannelsView(props: &TvChannelsViewProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let config_ctx = use_context::<ConfigContext>();
    let copy_to_clipboard = use_clipboard_copy();

    let can_system_write = services.auth.has_permission(Permission::SystemWrite);
    let can_edit_sources =
        services.auth.has_permission(Permission::SourceRead) && services.auth.has_permission(Permission::SourceWrite);

    let channels = use_state(Vec::<TvChannelStatusDto>::new);
    let loading = use_state(|| false);
    let selected_channel_id = use_state(|| None::<String>);
    // The status poll runs from an interval created once per
    // activation; it reads the live selection here, not the value
    // its closure captured.
    let selected_channel_ref = use_mut_ref(|| None::<String>);
    {
        let selected_channel_ref = selected_channel_ref.clone();
        use_effect_with((*selected_channel_id).clone(), move |selected| {
            *selected_channel_ref.borrow_mut() = selected.clone();
        });
    }
    let guide_hours = use_state(|| 12u64);
    let guide_offset = use_state(|| 0usize);
    let guide_page = use_state(|| None::<TvChannelGuidePageDto>);
    let guide_loading = use_state(|| false);
    let preview_modal = use_state(|| None::<PreviewModalState>);
    let edit_target = use_state(|| None::<EditChannelTarget>);
    let popup_anchor_ref = use_state(|| None::<Element>);
    let popup_is_open = use_state(|| false);
    let selected_action_id = use_state(|| None::<String>);
    // Generations of the in-flight status and guide fetches: a
    // late answer of an older fetch must not overwrite newer
    // state after a channel, page, or refresh change.
    let status_generation = use_mut_ref(|| 0u64);
    let guide_generation = use_mut_ref(|| 0u64);
    // Bumped whenever the guide must refetch without its normal
    // inputs (channel, hours, page) changing. The counter cell
    // owns the sequence because effect and async captures of
    // the state handle hold a stale snapshot.
    let guide_revision = use_state(|| 0u32);
    let guide_revision_counter = use_mut_ref(|| 0u32);
    let edit_saving = use_state(|| false);

    let refresh_statuses = {
        let services = services.clone();
        let channels = channels.clone();
        let loading = loading.clone();
        let selected_channel_id = selected_channel_id.clone();
        let selected_channel_ref = selected_channel_ref.clone();
        let status_generation = status_generation.clone();
        Callback::from(move |show_spinner: bool| {
            let services = services.clone();
            let channels = channels.clone();
            let loading = loading.clone();
            let selected_channel_id = selected_channel_id.clone();
            let selected_channel_ref = selected_channel_ref.clone();
            let status_generation = status_generation.clone();
            let generation = {
                let mut gen = status_generation.borrow_mut();
                *gen += 1;
                *gen
            };
            if show_spinner {
                loading.set(true);
            }
            yew::platform::spawn_local(async move {
                let result = services.tv_channels.list_status().await;
                if !generation_is_current(generation, *status_generation.borrow()) {
                    return;
                }
                match result {
                    Ok(list) => {
                        let current = selected_channel_ref.borrow().clone();
                        let still_present = current.as_ref().is_some_and(|id| list.iter().any(|ch| &ch.id == id));
                        if !still_present {
                            let first = list.first().map(|ch| ch.id.clone());
                            *selected_channel_ref.borrow_mut() = first.clone();
                            selected_channel_id.set(first);
                        }
                        channels.set(list);
                    }
                    Err(err) => {
                        if show_spinner {
                            services.toastr.error(err.to_string());
                        }
                    }
                }
                loading.set(false);
            });
        })
    };

    {
        let refresh_statuses = refresh_statuses.clone();
        let status_generation = status_generation.clone();
        use_effect_with(props.active, move |active| {
            let interval = if *active {
                refresh_statuses.emit(true);
                let refresh = refresh_statuses.clone();
                Some(Interval::new(STATUS_POLL_INTERVAL_MS, move || {
                    refresh.emit(false);
                }))
            } else {
                None
            };
            let status_generation = status_generation.clone();
            move || {
                drop(interval);
                *status_generation.borrow_mut() += 1;
            }
        });
    }

    {
        let services = services.clone();
        let refresh_statuses = refresh_statuses.clone();
        let guide_revision = guide_revision.clone();
        let guide_revision_counter = guide_revision_counter.clone();
        let active = props.active;
        use_effect_with(active, move |&is_active| {
            let sub_id = if is_active {
                let refresh = refresh_statuses.clone();
                let guide_revision = guide_revision.clone();
                let guide_revision_counter = guide_revision_counter.clone();
                Some(services.event.subscribe(move |msg| {
                    if matches!(msg, EventMessage::ConfigChange(ConfigType::Sources)) {
                        refresh.emit(false);
                        bump_guide_revision(&guide_revision_counter, &guide_revision);
                    }
                }))
            } else {
                None
            };
            move || {
                if let Some(id) = sub_id {
                    services.event.unsubscribe(id);
                }
            }
        });
    }

    {
        let services = services.clone();
        let guide_page = guide_page.clone();
        let guide_loading = guide_loading.clone();
        let guide_generation = guide_generation.clone();
        use_effect_with(
            (props.active, (*selected_channel_id).clone(), *guide_hours, *guide_offset, *guide_revision),
            move |(active, channel_id, hours, offset, _revision)| {
                let guide_generation = guide_generation.clone();
                let generation = {
                    let mut gen = guide_generation.borrow_mut();
                    *gen += 1;
                    *gen
                };
                if *active {
                    if let Some(id) = channel_id.clone() {
                        let services = services.clone();
                        let guide_page = guide_page.clone();
                        let guide_loading = guide_loading.clone();
                        let guide_generation = guide_generation.clone();
                        let hours = *hours;
                        let offset = *offset;
                        guide_loading.set(true);
                        yew::platform::spawn_local(async move {
                            let result = services.tv_channels.get_guide(&id, hours, offset, GUIDE_PAGE_LIMIT).await;
                            if !generation_is_current(generation, *guide_generation.borrow()) {
                                return;
                            }
                            match result {
                                Ok(page) => guide_page.set(page),
                                Err(err) => {
                                    services.toastr.error(err.to_string());
                                    guide_page.set(None);
                                }
                            }
                            guide_loading.set(false);
                        });
                    } else if guide_loading_should_clear(*active, false) {
                        guide_page.set(None);
                        guide_loading.set(false);
                    }
                }
                move || {
                    *guide_generation.borrow_mut() += 1;
                }
            },
        );
    }

    let columns = use_memo((), |()| {
        vec![
            TableColumn {
                id: "actions".into(),
                label: TableColumnLabel::Text("".into()),
                default_visible: true,
                can_hide: false,
                can_reorder: false,
                available: true,
                content: true,
                sortable: false,
            },
            TableColumn {
                id: "number".into(),
                label: TableColumnLabel::TranslationKey("LABEL.NUMBER".into()),
                default_visible: true,
                can_hide: false,
                can_reorder: false,
                available: true,
                content: true,
                sortable: false,
            },
            TableColumn {
                id: "name".into(),
                label: TableColumnLabel::TranslationKey("LABEL.NAME".into()),
                default_visible: true,
                can_hide: false,
                can_reorder: false,
                available: true,
                content: true,
                sortable: false,
            },
            TableColumn {
                id: "state".into(),
                label: TableColumnLabel::TranslationKey("LABEL.STATE".into()),
                default_visible: true,
                can_hide: false,
                can_reorder: false,
                available: true,
                content: true,
                sortable: false,
            },
            TableColumn {
                id: "viewers".into(),
                label: TableColumnLabel::TranslationKey("LABEL.TV_CHANNEL_VIEWERS".into()),
                default_visible: true,
                can_hide: false,
                can_reorder: false,
                available: true,
                content: true,
                sortable: false,
            },
            TableColumn {
                id: "now_playing".into(),
                label: TableColumnLabel::TranslationKey("LABEL.TV_CHANNEL_NOW_PLAYING".into()),
                default_visible: true,
                can_hide: false,
                can_reorder: false,
                available: true,
                content: true,
                sortable: false,
            },
        ]
    });

    let handle_popup_close = {
        let popup_is_open = popup_is_open.clone();
        Callback::from(move |()| popup_is_open.set(false))
    };

    let handle_popup_click = {
        let popup_anchor_ref = popup_anchor_ref.clone();
        let popup_is_open = popup_is_open.clone();
        let selected_action_id = selected_action_id.clone();
        Callback::from(move |(name, event): (String, MouseEvent)| {
            // The button name is the channel id, never a row index:
            // the poll can reorder rows under the open popup.
            selected_action_id.set(Some(name));
            popup_anchor_ref.set(event.target_dyn_into::<Element>());
            popup_is_open.set(true);
        })
    };

    let header_keys =
        ["", "LABEL.NUMBER", "LABEL.NAME", "LABEL.STATE", "LABEL.TV_CHANNEL_VIEWERS", "LABEL.TV_CHANNEL_NOW_PLAYING"];
    let render_header_cell = {
        let translate = translate.clone();
        Callback::<usize, Html>::from(move |col| {
            let key = header_keys.get(col).copied().unwrap_or("");
            if key.is_empty() {
                html! {}
            } else {
                html! { { translate.t(key) } }
            }
        })
    };

    let render_data_cell = {
        let translate = translate.clone();
        let on_popup = handle_popup_click.clone();
        Callback::<(usize, usize, Rc<TvChannelStatusDto>), Html>::from(
            move |(_row, col, item): (usize, usize, Rc<TvChannelStatusDto>)| match col {
                0 => html! {
                    <IconButton name={item.id.clone()} icon="Popup" class="tp__icon-button" onclick={on_popup.clone()} />
                },
                1 => html! {
                    { item.number.map_or_else(|| "-".to_string(), |n| n.to_string()) }
                },
                2 => html! {
                    <span class="tp__tv-channels__name">{ &item.name }</span>
                },
                3 => {
                    let badge_cls = classes!(
                        "tp__tv-status-badge",
                        format!("tp__tv-status-badge--{}", state_badge_modifier(item.state))
                    );
                    html! {
                        <div class="tp__tv-channels__state-cell">
                            <span class={badge_cls}>{ translate.t(state_label_key(item.state)) }</span>
                            { if let Some(err) = item.error.as_ref() {
                                html! { <span class="tp__tv-channels__state-error" title={err.clone()}>{ err }</span> }
                            } else {
                                html! {}
                            } }
                        </div>
                    }
                }
                4 => html! { { item.viewers.to_string() } },
                5 => {
                    if let Some(now) = item.now_playing.as_ref() {
                        let pct = progress_percent(now.elapsed_ms, now.duration_ms);
                        html! {
                            <div class="tp__tv-channels__now-playing">
                                <div class="tp__tv-channels__now-playing-head">
                                    <span class="tp__tv-channels__now-playing-title">{ &now.title }</span>
                                    <span class="tp__tv-kind-badge">{ translate.t(playout_kind_label_key(now.kind)) }</span>
                                </div>
                                <div class="tp__tv-channels__progress-row">
                                    <div class="tp__tv-channels__progress-track">
                                        <div class="tp__tv-channels__progress-fill" style={format!("width: {pct:.1}%")} />
                                    </div>
                                    <span class="tp__tv-channels__progress-time">
                                        { format!("{} / {}", format_ms_hms(now.elapsed_ms), format_ms_hms(now.duration_ms)) }
                                    </span>
                                </div>
                            </div>
                        }
                    } else {
                        html! { <span class="tp__tv-channels__empty-cell">{ "-" }</span> }
                    }
                }
                _ => html! {},
            },
        )
    };

    let items = Rc::new((*channels).iter().cloned().map(Rc::new).collect::<Vec<_>>());
    let definition = Rc::new(TableDefinition::<TvChannelStatusDto> {
        table_id: "tv_channels_live".into(),
        columns: Rc::new((*columns).clone()),
        row_key: Callback::from(|(_, item): (usize, Rc<TvChannelStatusDto>)| item.id.clone().into()),
        items: Some(items),
        on_sort: Callback::noop(),
        render_header_cell,
        render_data_cell,
    });

    let on_menu_click = {
        let popup_is_open = popup_is_open.clone();
        let selected_action_id = selected_action_id.clone();
        let channels = channels.clone();
        let selected_channel_id = selected_channel_id.clone();
        let guide_offset = guide_offset.clone();
        let guide_revision = guide_revision.clone();
        let guide_revision_counter = guide_revision_counter.clone();
        let preview_modal = preview_modal.clone();
        let edit_target = edit_target.clone();
        let config_ctx = config_ctx.clone();
        let services = services.clone();
        let refresh_statuses = refresh_statuses.clone();
        let translate = translate.clone();
        Callback::from(move |(name, _): (String, MouseEvent)| {
            popup_is_open.set(false);
            let Some(action_id) = (*selected_action_id).clone() else {
                return;
            };
            let Some(status) = channel_by_id(&channels, &action_id).cloned() else {
                return;
            };
            match name.as_str() {
                "preview" => {
                    let services = services.clone();
                    let preview_modal = preview_modal.clone();
                    let channel_name = status.name.clone();
                    let channel_id = status.id.clone();
                    let unavailable = translate.t("LABEL.TV_CHANNEL_PREVIEW_UNAVAILABLE");
                    yew::platform::spawn_local(async move {
                        match services.tv_channels.get_preview_urls(&channel_id).await {
                            Ok(Some(urls)) => preview_modal.set(Some(PreviewModalState { channel_name, urls })),
                            Ok(None) => services.toastr.error(unavailable),
                            Err(err) => services.toastr.error(err.to_string()),
                        }
                    });
                }
                "guide" => {
                    let mut next_selected = (*selected_channel_id).clone();
                    let mut next_offset = *guide_offset;
                    let next_rev = select_guide_channel_state(
                        &mut next_selected,
                        &mut next_offset,
                        &mut guide_revision_counter.borrow_mut(),
                        &status.id,
                    );
                    selected_channel_id.set(next_selected);
                    guide_offset.set(next_offset);
                    guide_revision.set(next_rev);
                }
                "restart" if can_system_write => {
                    let services = services.clone();
                    let refresh_statuses = refresh_statuses.clone();
                    let guide_revision = guide_revision.clone();
                    let guide_revision_counter = guide_revision_counter.clone();
                    let channel_id = status.id.clone();
                    let msg = translate.t("MESSAGES.TV_CHANNEL_RESTARTED");
                    yew::platform::spawn_local(async move {
                        match services.tv_channels.restart_channel(&channel_id).await {
                            Ok(()) => {
                                services.toastr.success(msg);
                                refresh_statuses.emit(false);
                                bump_guide_revision(&guide_revision_counter, &guide_revision);
                            }
                            Err(err) => services.toastr.error(err.to_string()),
                        }
                    });
                }
                "edit" if can_edit_sources => {
                    if let Some(cfg) = config_ctx.as_ref().and_then(|c| c.config.as_ref()) {
                        if let Some((directories, channel, siblings)) =
                            find_edit_target(&cfg.sources, &status.input_name, &status.name)
                        {
                            edit_target.set(Some(EditChannelTarget {
                                input_name: status.input_name.clone(),
                                original_channel_name: status.name.clone(),
                                directories,
                                channel,
                                siblings,
                            }));
                        }
                    }
                }
                _ => {}
            }
        })
    };

    let on_edit_save = {
        let edit_target = edit_target.clone();
        let edit_saving = edit_saving.clone();
        let guide_revision = guide_revision.clone();
        let guide_revision_counter = guide_revision_counter.clone();
        let config_ctx = config_ctx.clone();
        let services = services.clone();
        let refresh_statuses = refresh_statuses.clone();
        let translate = translate.clone();
        Callback::from(move |updated: TvChannelDto| {
            // One save at a time: a second click while saving
            // would resend the same revision and toast a
            // spurious conflict after the first save landed.
            if *edit_saving {
                return;
            }
            let Some(target) = (*edit_target).clone() else {
                return;
            };
            let app_config = config_ctx.as_ref().and_then(|c| c.config.as_ref());
            let mut next_edit_target = Some(target.clone());
            let next_sources = match apply_channel_save_prepare_result(
                prepare_channel_save_sources(
                    app_config.map(|cfg| &cfg.sources),
                    &target.input_name,
                    &target.original_channel_name,
                    updated,
                ),
                &mut next_edit_target,
            ) {
                Ok(sources) => sources,
                Err(err_key) => {
                    services.toastr.error(translate.t(err_key));
                    edit_target.set(next_edit_target);
                    return;
                }
            };
            let Some(app_config) = app_config else {
                return;
            };
            let revision = services.config.sources_revision_for(app_config);
            let services = services.clone();
            let edit_target = edit_target.clone();
            let edit_saving = edit_saving.clone();
            let guide_revision = guide_revision.clone();
            let guide_revision_counter = guide_revision_counter.clone();
            let refresh_statuses = refresh_statuses.clone();
            let success_msg = translate.t("MESSAGES.SAVE.SOURCES_CONFIG.SUCCESS");
            edit_saving.set(true);
            yew::platform::spawn_local(async move {
                match services.config.save_sources(next_sources, revision).await {
                    Ok(_) => {
                        services.toastr.success(success_msg);
                        let _ = services.config.get_server_config().await;
                        edit_target.set(None);
                        refresh_statuses.emit(false);
                        bump_guide_revision(&guide_revision_counter, &guide_revision);
                    }
                    Err(err) => services.toastr.error(err.to_string()),
                }
                edit_saving.set(false);
            });
        })
    };

    let preview_dialog = if let Some(preview) = (*preview_modal).clone() {
        let preview_modal_close = preview_modal.clone();
        let hls_full = absolute_preview_url(&preview.urls.hls_url);
        let ts_full = absolute_preview_url(&preview.urls.ts_url);
        let copy_hls = copy_to_clipboard.clone();
        let copy_ts = copy_to_clipboard.clone();
        let hls_copy_val = hls_full.clone();
        let ts_copy_val = ts_full.clone();

        let actions = DialogActions {
            left: None,
            right: vec![DialogAction::new_focused(
                "close",
                "LABEL.CLOSE",
                DialogResult::Ok,
                Some("Close".to_owned()),
                Some("secondary".to_string()),
            )],
        };
        let hls_supported = browser_supports_hls();
        let content = html! {
            <div class="tp__tv-preview-dialog">
                <h2>{ format!("{} - {}", translate.t("LABEL.PREVIEW"), preview.channel_name) }</h2>
                <div class="tp__tv-preview-dialog__body">
                    if hls_supported {
                        <video
                            class="tp__tv-preview-dialog__video"
                            controls={true}
                            autoplay={true}
                            playsinline={true}
                            src={preview.urls.hls_url.clone()}
                        />
                    } else {
                        <p class="tp__tv-preview-dialog__hint">{ translate.t("LABEL.TV_CHANNEL_PREVIEW_HLS_UNSUPPORTED") }</p>
                    }
                    <div class="tp__tv-preview-dialog__urls">
                        <div class="tp__tv-preview-dialog__url-row">
                            <span class="tp__tv-preview-dialog__url-label">{ "HLS" }</span>
                            <Input name="preview_hls_url" value={hls_full} readonly={true} />
                            <IconButton
                                name="copy_hls"
                                icon="Copy"
                                hint={translate.t("LABEL.COPY")}
                                onclick={Callback::from(move |_| copy_hls.emit(hls_copy_val.clone()))}
                            />
                        </div>
                        <div class="tp__tv-preview-dialog__url-row">
                            <span class="tp__tv-preview-dialog__url-label">{ "MPEG-TS" }</span>
                            <Input name="preview_ts_url" value={ts_full} readonly={true} />
                            <IconButton
                                name="copy_ts"
                                icon="Copy"
                                hint={translate.t("LABEL.COPY")}
                                onclick={Callback::from(move |_| copy_ts.emit(ts_copy_val.clone()))}
                            />
                        </div>
                    </div>
                </div>
            </div>
        };
        html! {
            <ContentDialog
                content={content}
                actions={actions}
                close_on_backdrop_click={true}
                close_on_confirm={true}
                on_confirm={Callback::from(move |_| preview_modal_close.set(None))}
            />
        }
    } else {
        html! {}
    };

    let edit_dialog = if let Some(target) = (*edit_target).clone() {
        let edit_target_close = edit_target.clone();
        html! {
            <TvChannelDialog
                initial={Some(target.channel)}
                siblings={target.siblings}
                directories={target.directories}
                on_save={on_edit_save}
                on_close={Callback::from(move |()| edit_target_close.set(None))}
            />
        }
    } else {
        html! {}
    };

    let hours_options = Rc::new(
        [6u64, 12, 24, 48]
            .into_iter()
            .map(|h| DropDownOption::new(&h.to_string(), html! { { format!("{h}h") } }, *guide_hours == h))
            .collect::<Vec<_>>(),
    );

    let guide_panel =
        render_guide_panel(&translate, &guide_page, *guide_loading, hours_options, &guide_hours, &guide_offset);

    html! {
        <div class="tp__tv-channels tp__list-view">
            <div class="tp__list-view__header">
                <h1>{ translate.t("LABEL.TV_CHANNELS") }</h1>
                <div class="tp__tv-channels__header-actions">
                    <IconButton
                        name="refresh_tv_channels"
                        icon="Refresh"
                        hint={translate.t("LABEL.REFRESH")}
                        onclick={Callback::from({ let guide_revision = guide_revision.clone(); let guide_revision_counter = guide_revision_counter.clone(); move |_| {
                            refresh_statuses.emit(true);
                            bump_guide_revision(&guide_revision_counter, &guide_revision);
                        } })}
                    />
                </div>
            </div>
            <div class="tp__tv-channels__content">
                <Card class="tp__tv-channels__table-card">
                    { if channels.is_empty() && !*loading {
                        html! { <NoContent /> }
                    } else {
                        html! {
                            <div class="tp__tv-channels__table-wrap">
                                <Table::<TvChannelStatusDto> definition={definition} />
                                <PopupMenu
                                    is_open={*popup_is_open}
                                    anchor_ref={(*popup_anchor_ref).clone()}
                                    on_close={handle_popup_close}
                                >
                                    <MenuItem icon="Play" name="preview" label={translate.t("LABEL.PREVIEW")} onclick={&on_menu_click} />
                                    <MenuItem icon="Epg" name="guide" label={translate.t("LABEL.TV_CHANNEL_GUIDE")} onclick={&on_menu_click} />
                                    { if can_system_write {
                                        html! {
                                            <MenuItem icon="Refresh" name="restart" label={translate.t("LABEL.RESTART")} onclick={&on_menu_click} />
                                        }
                                    } else {
                                        html! {}
                                    } }
                                    { if can_edit_sources {
                                        html! {
                                            <>
                                                <hr />
                                                <MenuItem icon="Edit" name="edit" label={translate.t("LABEL.EDIT")} onclick={&on_menu_click} />
                                            </>
                                        }
                                    } else {
                                        html! {}
                                    } }
                                </PopupMenu>
                            </div>
                        }
                    } }
                </Card>
                { guide_panel }
            </div>
            { preview_dialog }
            { edit_dialog }
        </div>
    }
}

fn render_guide_panel(
    translate: &YewI18n,
    guide_page: &Option<TvChannelGuidePageDto>,
    guide_loading: bool,
    hours_options: Rc<Vec<DropDownOption>>,
    guide_hours: &UseStateHandle<u64>,
    guide_offset: &UseStateHandle<usize>,
) -> Html {
    let on_hours_select = {
        let guide_hours = guide_hours.clone();
        let guide_offset = guide_offset.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| {
            if let DropDownSelection::Single(val) = selection {
                if let Ok(hours) = val.parse::<u64>() {
                    guide_hours.set(hours);
                    guide_offset.set(0);
                }
            }
        })
    };

    let (title_suffix, bounds_text, has_prev, has_next, prev_offset, next_offset) = if let Some(page) = guide_page {
        let bounds = guide_page_bounds(page.offset, page.items.len(), page.total)
            .map_or_else(|| format!("0 / {}", page.total), |(s, e)| format!("{s}-{e} / {}", page.total));
        let prev = page.offset.saturating_sub(GUIDE_PAGE_LIMIT);
        let next = page.offset.saturating_add(GUIDE_PAGE_LIMIT);
        (
            format!(" - {}", page.channel_name),
            bounds,
            can_prev_page(page.offset),
            can_next_page(page.offset, page.items.len(), page.total),
            prev,
            next,
        )
    } else {
        (String::new(), String::new(), false, false, 0, 0)
    };

    let on_prev = {
        let guide_offset = guide_offset.clone();
        Callback::from(move |_| {
            if has_prev {
                guide_offset.set(prev_offset);
            }
        })
    };
    let on_next = {
        let guide_offset = guide_offset.clone();
        Callback::from(move |_| {
            if has_next {
                guide_offset.set(next_offset);
            }
        })
    };

    html! {
        <Card class="tp__tv-guide">
            <div class="tp__tv-guide__header">
                <h2>{ format!("{}{}", translate.t("LABEL.TV_CHANNEL_GUIDE"), title_suffix) }</h2>
                <div class="tp__tv-guide__controls">
                    <Select name="tv_guide_hours" options={hours_options} on_select={on_hours_select} />
                    { if bounds_text.is_empty() {
                        html! {}
                    } else {
                        html! { <span class="tp__tv-guide__range">{ bounds_text }</span> }
                    } }
                    <IconButton
                        name="tv_guide_prev"
                        icon="ChevronLeft"
                        class={if has_prev { "" } else { "disabled" }}
                        onclick={on_prev}
                    />
                    <IconButton
                        name="tv_guide_next"
                        icon="ChevronRight"
                        class={if has_next { "" } else { "disabled" }}
                        onclick={on_next}
                    />
                </div>
            </div>
            <div class="tp__tv-guide__timeline">
                { match guide_page {
                    None if guide_loading => html! { <div class="tp__tv-guide__empty">{ "..." }</div> },
                    None => html! { <NoContent /> },
                    Some(page) if page.items.is_empty() => html! { <NoContent /> },
                    Some(page) => page.items.iter().map(|item| {
                        let row_cls = classes!("tp__tv-guide__item", item.is_current.then_some("tp__tv-guide__item--current"));
                        html! {
                            <div class={row_cls}>
                                <span class="tp__tv-guide__time">{ format_guide_item_time(item.start_utc_ms, item.stop_utc_ms) }</span>
                                <span class="tp__tv-guide__title">{ &item.title }</span>
                                { if item.is_current {
                                    html! { <span class="tp__tv-guide__live">{ translate.t("LABEL.LIVE") }</span> }
                                } else {
                                    html! {}
                                } }
                                <span class="tp__tv-kind-badge">{ translate.t(playout_kind_label_key(item.kind)) }</span>
                                <span class="tp__tv-guide__duration">{ format_ms_hms(item.duration_ms) }</span>
                            </div>
                        }
                    }).collect::<Html>(),
                } }
            </div>
        </Card>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::{
        model::{ConfigInputDto, InputType, TvCollectionDto, TvScheduleItemDto},
        utils::Internable,
    };

    #[test]
    fn progress_percent_clamps_and_handles_zero_duration() {
        assert_eq!(progress_percent(500, 0), 0.0);
        assert_eq!(progress_percent(0, 1000), 0.0);
        assert_eq!(progress_percent(500, 1000), 50.0);
        assert_eq!(progress_percent(2000, 1000), 100.0);
    }

    #[test]
    fn guide_paging_bounds_and_flags_work_for_empty_and_partial_pages() {
        assert_eq!(guide_page_bounds(0, 0, 0), None);
        assert_eq!(guide_page_bounds(0, 20, 45), Some((1, 20)));
        assert!(!can_prev_page(0));
        assert!(can_next_page(0, 20, 45));

        assert_eq!(guide_page_bounds(40, 5, 45), Some((41, 45)));
        assert!(can_prev_page(40));
        assert!(!can_next_page(40, 5, 45));
    }

    #[test]
    fn state_and_kind_label_keys_cover_all_variants() {
        assert_eq!(state_label_key(TvChannelRuntimeState::Idle), "LABEL.TV_CHANNEL_STATE_IDLE");
        assert_eq!(state_label_key(TvChannelRuntimeState::Starting), "LABEL.TV_CHANNEL_STATE_STARTING");
        assert_eq!(state_label_key(TvChannelRuntimeState::Running), "LABEL.TV_CHANNEL_STATE_RUNNING");
        assert_eq!(state_label_key(TvChannelRuntimeState::Error), "LABEL.TV_CHANNEL_STATE_ERROR");
        assert_eq!(playout_kind_label_key(TvPlayoutItemKindDto::Scheduled), "LABEL.TV_CHANNEL_KIND_SCHEDULED");
        assert_eq!(playout_kind_label_key(TvPlayoutItemKindDto::Filler), "LABEL.TV_CHANNEL_KIND_FILLER");
        assert_eq!(playout_kind_label_key(TvPlayoutItemKindDto::Slate), "LABEL.TV_CHANNEL_KIND_SLATE");
    }

    #[test]
    fn format_time_window_utc_offset_formats_hour_and_minute() {
        assert_eq!(format_time_window_utc_offset(0, 3_600_000, 0), "00:00 - 01:00");
        assert_eq!(format_time_window_utc_offset(0, 3_600_000, 7200), "02:00 - 03:00");
    }

    #[test]
    fn find_and_apply_channel_update_mutates_matching_channel_only() {
        let ch1 = TvChannelDto {
            name: "One".intern(),
            number: Some(1),
            schedule: vec![TvScheduleItemDto {
                collection: TvCollectionDto { filter: Some("Group ~ \"A\"".to_string()) },
                ..TvScheduleItemDto::default()
            }],
            ..TvChannelDto::default()
        };
        let ch2 = TvChannelDto {
            name: "Two".intern(),
            number: Some(2),
            schedule: vec![TvScheduleItemDto::default()],
            ..TvChannelDto::default()
        };
        let mut input = ConfigInputDto::new_with_type(InputType::TvChannel);
        input.name = "tv_in".intern();
        input.directories = vec!["Movies".to_string()];
        input.channels = Some(vec![ch1, ch2]);
        let mut sources = SourcesConfigDto { inputs: vec![input], ..SourcesConfigDto::default() };

        let (dirs, found, siblings) = find_edit_target(&sources, "tv_in", "One").expect("channel found");
        assert_eq!(dirs, vec!["Movies".to_string()]);
        assert_eq!(found.number, Some(1));
        assert_eq!(siblings.len(), 1);
        assert_eq!(siblings[0].name.as_ref(), "Two");

        let mut updated = found;
        updated.number = Some(101);
        assert!(apply_channel_update(&mut sources, "tv_in", "One", updated));
        assert_eq!(sources.inputs[0].channels.as_ref().expect("channels")[0].number, Some(101));
    }

    fn status(id: &str, name: &str) -> TvChannelStatusDto {
        TvChannelStatusDto {
            id: id.to_string(),
            input_name: "tv_in".to_string(),
            name: name.to_string(),
            number: None,
            logo: None,
            state: TvChannelRuntimeState::Idle,
            error: None,
            viewers: 0,
            now_playing: None,
            restart_pending: false,
        }
    }

    #[test]
    fn popup_actions_resolve_the_channel_by_id_not_the_row() {
        let channels = vec![status("a", "Alpha"), status("b", "Beta"), status("c", "Gamma")];
        assert_eq!(channel_by_id(&channels, "c").map(|ch| ch.name.as_str()), Some("Gamma"));
        assert_eq!(channel_by_id(&channels, "missing"), None);
        // After a poll dropped the first row, id "c" still names
        // Gamma even though its index moved.
        let polled = vec![status("b", "Beta"), status("c", "Gamma")];
        assert_eq!(channel_by_id(&polled, "c").map(|ch| ch.name.as_str()), Some("Gamma"));
    }

    #[test]
    fn stale_fetch_generations_are_dropped_and_hls_support_needs_a_positive_answer() {
        assert!(generation_is_current(3, 3));
        assert!(!generation_is_current(2, 3));
        assert!(!generation_is_current(4, 3));
        assert!(can_play_hls("maybe"));
        assert!(!can_play_hls(""));
    }

    #[test]
    fn guide_revision_bumps_stay_monotonic_from_a_stale_snapshot() {
        let mut counter = 41u32;
        assert_eq!(next_guide_revision_value(&mut counter), 42);
        assert_eq!(
            next_guide_revision_value(&mut counter),
            43,
            "the shared counter advances even when the caller's snapshot is stale"
        );
        let mut counter = u32::MAX;
        assert_eq!(next_guide_revision_value(&mut counter), 0);
        assert_eq!(next_guide_revision_value(&mut counter), 1);
    }

    #[test]
    fn empty_guide_selection_clears_loading() {
        assert!(guide_loading_should_clear(true, false));
        assert!(!guide_loading_should_clear(true, true));
        assert!(!guide_loading_should_clear(false, false));
        assert!(!guide_loading_should_clear(false, true));
    }

    #[test]
    fn format_time_window_uses_each_timestamps_own_offset_across_dst() {
        // Simulated DST transition at t = 1_000_000: +3600 before, +7200 at/after.
        let dst_offset = |secs: i64| if secs < 1_000_000 { 3600 } else { 7200 };
        // Start before transition (00:00 UTC -> 01:00), stop after (1_000_000s = 1970-01-12 13:46:40 UTC -> 15:46).
        let formatted = format_time_window_with_offset(0, 1_000_000_000, dst_offset);
        assert_eq!(formatted, "01:00 - 15:46");
    }

    #[test]
    fn selecting_guide_for_already_selected_channel_advances_revision() {
        let mut selected = Some("ch-1".to_string());
        let mut offset = 0usize;
        let mut counter = 5u32;
        let rev = select_guide_channel_state(&mut selected, &mut offset, &mut counter, "ch-1");
        assert_eq!(selected.as_deref(), Some("ch-1"));
        assert_eq!(offset, 0);
        assert_eq!(rev, 6);
    }

    #[test]
    fn prepare_channel_save_sources_errors_when_config_or_channel_is_missing() {
        let updated = TvChannelDto { name: "Renamed".intern(), ..TvChannelDto::default() };
        assert_eq!(
            prepare_channel_save_sources(None, "tv_in", "One", updated.clone()),
            Err("MESSAGES.SAVE.SOURCES_CONFIG.FAIL")
        );
        let empty = SourcesConfigDto::default();
        assert_eq!(
            prepare_channel_save_sources(Some(&empty), "tv_in", "One", updated),
            Err("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION")
        );
    }

    #[test]
    fn stale_channel_save_keeps_edit_dialog_draft_open() {
        let mut target = Some(EditChannelTarget {
            input_name: "tv_in".to_string(),
            original_channel_name: "One".to_string(),
            channel: TvChannelDto { name: "One".intern(), ..TvChannelDto::default() },
            siblings: Vec::new(),
            directories: Vec::new(),
        });
        let updated = TvChannelDto { name: "DraftName".intern(), ..TvChannelDto::default() };
        let empty = SourcesConfigDto::default();
        let res = apply_channel_save_prepare_result(
            prepare_channel_save_sources(Some(&empty), "tv_in", "One", updated),
            &mut target,
        );
        assert_eq!(res, Err("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION"));
        assert!(target.is_some(), "prepare failure must keep the edit dialog and draft open");
    }
}
