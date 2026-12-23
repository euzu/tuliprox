use crate::{
    app::{
        components::{
            input::Input, menu_item::MenuItem, popup_menu::PopupMenu, source_editor::TvChannelDialog, Breadcrumbs,
            Card, ContentDialog, DropDownOption, DropDownSelection, IconButton, NoContent, Select, Table, TableColumn,
            TableColumnLabel, TableDefinition, TextButton,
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

#[derive(Clone, Debug, PartialEq)]
struct EditChannelTarget {
    input_name: String,
    original_channel_name: String,
    directories: Vec<String>,
    channel: TvChannelDto,
    siblings: Vec<TvChannelDto>,
    open_id: u64,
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

/// Claims the single in-flight status poll slot. A slow poll
/// keeps the slot until it completes, so interval ticks in
/// between are skipped instead of invalidating its result.
fn begin_status_poll(in_flight: &mut Option<u64>, generation: u64) -> bool {
    if in_flight.is_some() {
        return false;
    }
    *in_flight = Some(generation);
    true
}

/// Releases the status poll slot when its owning generation
/// completes. A superseded generation never releases a newer
/// poll's slot.
fn finish_status_poll(in_flight: &mut Option<u64>, generation: u64) {
    if *in_flight == Some(generation) {
        *in_flight = None;
    }
}

/// The selection after a status refresh: the current channel
/// while it is still listed, otherwise the first listed channel.
fn selection_after_status_refresh(current: &Option<String>, list: &[TvChannelStatusDto]) -> Option<String> {
    match current {
        Some(id) if list.iter().any(|channel| &channel.id == id) => current.clone(),
        _ => list.first().map(|channel| channel.id.clone()),
    }
}

/// Whether a preview completion may open its dialog: only
/// while the TV channels view is still the active tab and the
/// request is still the latest one (a newer Preview action, or
/// leaving the tab, invalidates older completions).
fn preview_completion_should_open(is_active: bool, is_current: bool) -> bool { is_active && is_current }

/// Whether a manual Refresh may supersede a pending status
/// poll: interval ticks never do (a slow poll keeps its slot),
/// but an operator refresh invalidates the stalled generation
/// and starts a fresh poll instead of refreshing nothing.
fn status_poll_should_supersede(in_flight: bool, manual_refresh: bool) -> bool { in_flight && manual_refresh }

/// The guide page kept after a failed fetch: the last
/// successful page of the requested channel and window stays
/// (with its cursor) so paging remains usable; a page of
/// another channel or window never survives, because its
/// cursor is invalid under the requested selection.
fn guide_page_after_error(
    page: Option<TvChannelGuidePageDto>,
    requested_channel_id: &str,
    requested_window_hours: u64,
) -> Option<TvChannelGuidePageDto> {
    page.filter(|page| page.channel_id == requested_channel_id && page.window_hours == requested_window_hours)
}

/// Whether the displayed guide page may drive paging: it must
/// belong to the selected channel and the requested window,
/// and no fetch for that selection may still be running.
fn guide_page_matches_selection(
    page: Option<&TvChannelGuidePageDto>,
    selected_channel_id: Option<&str>,
    requested_window_hours: u64,
    loading: bool,
) -> bool {
    !loading
        && page.is_some_and(|page| {
            Some(page.channel_id.as_str()) == selected_channel_id && page.window_hours == requested_window_hours
        })
}

/// Accessible name for a row actions button: the translated
/// actions label plus the channel it acts on.
fn channel_actions_aria_label(actions_label: &str, channel_name: &str) -> String {
    format!("{actions_label}: {channel_name}")
}

/// Server guide time anchored when a page arrived: the server
/// timestamp plus monotonic elapsed time since receipt, so a
/// fast or slow workstation clock cannot move the LIVE
/// marker. A reading before receipt counts as zero elapsed.
#[derive(Clone, Copy, Debug, PartialEq)]
struct GuideClockAnchor {
    server_now_utc_ms: u64,
    received_at_ms: f64,
}

fn guide_now_utc_ms(anchor: Option<GuideClockAnchor>, current_ms: f64) -> u64 {
    anchor.map_or(0, |anchor| {
        let elapsed_ms = (current_ms - anchor.received_at_ms).max(0.0);
        anchor.server_now_utc_ms.saturating_add(elapsed_ms as u64)
    })
}

fn monotonic_now_ms() -> f64 {
    web_sys::window()
        .and_then(|window| window.performance())
        .map_or_else(js_sys::Date::now, |performance| performance.now())
}

/// Whether the config reload after a successful save failed
/// to deliver a fresh revision. The config service returns
/// its cached config when the reload request fails, so a
/// present config alone does not prove a fresh reload: it
/// counts as fresh when it lands past the submitted revision,
/// past the saved one too when another edit saved in between.
fn edit_save_reload_failed(
    saved_revision: Option<&str>,
    submitted_revision: Option<&str>,
    reloaded_revision: Option<&str>,
) -> bool {
    reloaded_revision.is_none() || (reloaded_revision == submitted_revision && reloaded_revision != saved_revision)
}

/// A save that landed on the server while its config reload
/// failed: the dialog stays open with the retry notice until
/// a reload delivers a fresh revision.
#[derive(Clone, Debug, PartialEq)]
struct EditReloadPending {
    open_id: u64,
    submitted_revision: Option<String>,
    saved_revision: Option<String>,
}

/// The sibling channels the editor dialog validates against:
/// re-resolved from the latest sources on every render, so a
/// change made while the dialog is open is reflected. Falls
/// back to the snapshot taken at open when the channel no
/// longer resolves. The draft and its conflict baseline (the
/// target channel itself) are untouched by the refresh.
fn live_edit_siblings(sources: &SourcesConfigDto, target: &EditChannelTarget) -> Vec<TvChannelDto> {
    find_edit_target(sources, &target.input_name, &target.original_channel_name)
        .map_or_else(|| target.siblings.clone(), |(_, _, siblings)| siblings)
}

/// Whether a finished edit save may close the dialog: only the
/// exact draft session it submitted, never a dialog opened for
/// another channel in the meantime.
fn edit_save_should_close(current_open_id: Option<u64>, submitted_open_id: u64) -> bool {
    current_open_id == Some(submitted_open_id)
}

/// Whether the guide item starting at `start_utc_ms` and stopping
/// at `stop_utc_ms` plays at `now_utc_ms` (start inclusive, stop
/// exclusive).
fn guide_item_is_current(start_utc_ms: u64, stop_utc_ms: u64, now_utc_ms: u64) -> bool {
    start_utc_ms <= now_utc_ms && now_utc_ms < stop_utc_ms
}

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
    revision_counter: &mut u32,
    channel_id: &str,
) -> u32 {
    *selected_channel_id = Some(channel_id.to_string());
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

fn prepare_channel_edit_save(
    target: &EditChannelTarget,
    sources: Option<&SourcesConfigDto>,
    updated: TvChannelDto,
) -> (Option<EditChannelTarget>, Result<SourcesConfigDto, &'static str>) {
    // A channel changed since the dialog opened must not be
    // overwritten by the stale draft: report a conflict and keep
    // the draft open. An unchanged channel still applies to the
    // latest sources, preserving edits to other channels.
    let unchanged = sources.is_some_and(|sources| {
        sources
            .inputs
            .iter()
            .find(|input| input.input_type.is_tv_channel() && input.name.as_ref() == target.input_name)
            .and_then(|input| input.channels.as_ref())
            .and_then(|channels| channels.iter().find(|ch| ch.name.as_ref() == target.original_channel_name))
            .is_some_and(|current| current == &target.channel)
    });
    if sources.is_some() && !unchanged {
        return (Some(target.clone()), Err("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION"));
    }
    let result = prepare_channel_save_sources(sources, &target.input_name, &target.original_channel_name, updated);
    // The prepare step never closes the dialog: the callback
    // installs this target on failure, and clears it only after
    // the async save succeeds.
    match result {
        Ok(sources) => (Some(target.clone()), Ok(sources)),
        Err(error) => (Some(target.clone()), Err(error)),
    }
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
    // Guide paging cursor: the stop time of the last item of the
    // previous page. A channel or window change resets it, and
    // the window anchor beside it keeps the paged slice stable,
    // so paging never skips a programme that falls out of the
    // live window between page requests.
    let guide_since = use_state(|| None::<u64>);
    let guide_since_stack = use_mut_ref(Vec::<Option<u64>>::new);
    let guide_anchor = use_mut_ref(|| None::<u64>);
    let guide_page = use_state(|| None::<TvChannelGuidePageDto>);
    let guide_loading = use_state(|| false);
    let preview_modal = use_state(|| None::<PreviewModalState>);
    let preview_generation = use_mut_ref(|| 0u64);
    let edit_target = use_state(|| None::<EditChannelTarget>);
    let popup_anchor_ref = use_state(|| None::<Element>);
    let popup_is_open = use_state(|| false);
    let selected_action_id = use_state(|| None::<String>);
    // Generations of the in-flight status and guide fetches: a
    // late answer of an older fetch must not overwrite newer
    // state after a channel, page, or refresh change.
    let status_generation = use_mut_ref(|| 0u64);
    let status_in_flight = use_mut_ref(|| None::<u64>);
    let active_ref = use_mut_ref(|| props.active);
    *active_ref.borrow_mut() = props.active;
    let edit_open_counter = use_mut_ref(|| 0u64);
    let guide_generation = use_mut_ref(|| 0u64);
    // Bumped whenever the guide must refetch without its normal
    // inputs (channel, hours, page) changing. The counter cell
    // owns the sequence because effect and async captures of
    // the state handle hold a stale snapshot.
    let guide_revision = use_state(|| 0u32);
    let guide_revision_counter = use_mut_ref(|| 0u32);
    let edit_saving = use_state(|| false);
    let edit_reload_pending = use_state(|| None::<EditReloadPending>);
    let edit_reload_retrying = use_state(|| false);
    // The open dialog identity the async completions check: a
    // state handle captured by an async task can hold a stale
    // snapshot, so every render refreshes the cells.
    let edit_open_id_ref = use_mut_ref(|| None::<u64>);
    let edit_pending_open_id_ref = use_mut_ref(|| None::<u64>);
    *edit_open_id_ref.borrow_mut() = (*edit_target).as_ref().map(|target| target.open_id);
    *edit_pending_open_id_ref.borrow_mut() = (*edit_reload_pending).as_ref().map(|pending| pending.open_id);
    let guide_clock = use_state(|| None::<GuideClockAnchor>);

    let refresh_statuses = {
        let services = services.clone();
        let channels = channels.clone();
        let loading = loading.clone();
        let selected_channel_id = selected_channel_id.clone();
        let selected_channel_ref = selected_channel_ref.clone();
        let status_generation = status_generation.clone();
        let status_in_flight = status_in_flight.clone();
        let guide_since = guide_since.clone();
        let guide_since_stack = guide_since_stack.clone();
        let guide_anchor = guide_anchor.clone();
        Callback::from(move |show_spinner: bool| {
            // One poll at a time: while a request is pending the
            // tick is skipped instead of invalidating the pending
            // result with a newer generation. A manual refresh
            // supersedes a stalled poll instead: bump the
            // generation so its late answer is ignored, release
            // the slot (its finish is generation-fenced), and
            // poll again at once.
            if status_poll_should_supersede(status_in_flight.borrow().is_some(), show_spinner) {
                *status_generation.borrow_mut() += 1;
                *status_in_flight.borrow_mut() = None;
            } else if status_in_flight.borrow().is_some() {
                return;
            }
            let services = services.clone();
            let channels = channels.clone();
            let loading = loading.clone();
            let selected_channel_id = selected_channel_id.clone();
            let selected_channel_ref = selected_channel_ref.clone();
            let status_generation = status_generation.clone();
            let status_in_flight = status_in_flight.clone();
            let guide_since = guide_since.clone();
            let guide_since_stack = guide_since_stack.clone();
            let guide_anchor = guide_anchor.clone();
            let generation = {
                let mut gen = status_generation.borrow_mut();
                *gen += 1;
                *gen
            };
            if !begin_status_poll(&mut status_in_flight.borrow_mut(), generation) {
                return;
            }
            if show_spinner {
                loading.set(true);
            }
            yew::platform::spawn_local(async move {
                let result = services.tv_channels.list_status().await;
                finish_status_poll(&mut status_in_flight.borrow_mut(), generation);
                if !generation_is_current(generation, *status_generation.borrow()) {
                    return;
                }
                match result {
                    Ok(list) => {
                        let current = selected_channel_ref.borrow().clone();
                        let next_selection = selection_after_status_refresh(&current, &list);
                        if next_selection != current {
                            *selected_channel_ref.borrow_mut() = next_selection.clone();
                            selected_channel_id.set(next_selection);
                            // A new channel opens its guide on the
                            // first page of a fresh window.
                            guide_since.set(None);
                            guide_since_stack.borrow_mut().clear();
                            *guide_anchor.borrow_mut() = None;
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
        let status_in_flight = status_in_flight.clone();
        let preview_generation = preview_generation.clone();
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
            let status_in_flight = status_in_flight.clone();
            move || {
                drop(interval);
                *status_generation.borrow_mut() += 1;
                *status_in_flight.borrow_mut() = None;
                *preview_generation.borrow_mut() += 1;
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
        let guide_anchor = guide_anchor.clone();
        let guide_clock = guide_clock.clone();
        use_effect_with(
            (props.active, (*selected_channel_id).clone(), *guide_hours, *guide_since, *guide_revision),
            move |(active, channel_id, hours, since, _revision)| {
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
                        let guide_anchor = guide_anchor.clone();
                        let guide_clock = guide_clock.clone();
                        let hours = *hours;
                        let since = *since;
                        let anchor = *guide_anchor.borrow();
                        guide_loading.set(true);
                        yew::platform::spawn_local(async move {
                            let result =
                                services.tv_channels.get_guide(&id, hours, 0, GUIDE_PAGE_LIMIT, anchor, since).await;
                            if !generation_is_current(generation, *guide_generation.borrow()) {
                                return;
                            }
                            match result {
                                Ok(Some(page)) => {
                                    if anchor.is_none() {
                                        *guide_anchor.borrow_mut() = Some(page.now_utc_ms);
                                    }
                                    // Resync the LIVE clock on every
                                    // page: server time plus monotonic
                                    // elapsed since this page arrived.
                                    guide_clock.set(Some(GuideClockAnchor {
                                        server_now_utc_ms: page.now_utc_ms,
                                        received_at_ms: monotonic_now_ms(),
                                    }));
                                    guide_page.set(Some(page));
                                }
                                Ok(None) => {
                                    guide_clock.set(None);
                                    guide_page.set(None);
                                }
                                Err(err) => {
                                    services.toastr.error(err.to_string());
                                    // Keep the last successful page
                                    // of this channel and window (and
                                    // its cursor) so paging stays
                                    // usable; another channel's or
                                    // window's page never survives.
                                    guide_page.set(guide_page_after_error((*guide_page).clone(), &id, hours));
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
                    <IconButton
                        name={item.id.clone()}
                        icon="Popup"
                        class="tp__icon-button"
                        aria_label={Some(channel_actions_aria_label(&translate.t("LABEL.ACTIONS"), &item.name))}
                        onclick={on_popup.clone()}
                    />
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
        let guide_since = guide_since.clone();
        let guide_since_stack = guide_since_stack.clone();
        let guide_anchor = guide_anchor.clone();
        let guide_revision = guide_revision.clone();
        let guide_revision_counter = guide_revision_counter.clone();
        let preview_modal = preview_modal.clone();
        let preview_generation = preview_generation.clone();
        let active_ref = active_ref.clone();
        let edit_open_counter = edit_open_counter.clone();
        let edit_target = edit_target.clone();
        let edit_reload_pending = edit_reload_pending.clone();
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
                    let preview_generation = preview_generation.clone();
                    let active_ref = active_ref.clone();
                    let channel_name = status.name.clone();
                    let channel_id = status.id.clone();
                    let unavailable = translate.t("LABEL.TV_CHANNEL_PREVIEW_UNAVAILABLE");
                    let generation = {
                        let mut gen = preview_generation.borrow_mut();
                        *gen += 1;
                        *gen
                    };
                    yew::platform::spawn_local(async move {
                        // Only the latest Preview request may
                        // apply: an earlier completion arriving
                        // after a newer one must not replace its
                        // result, and leaving the tab invalidates
                        // every pending generation.
                        let is_current = || generation_is_current(generation, *preview_generation.borrow());
                        match services.tv_channels.get_preview_urls(&channel_id).await {
                            Ok(Some(urls)) => {
                                if preview_completion_should_open(*active_ref.borrow(), is_current()) {
                                    preview_modal.set(Some(PreviewModalState { channel_name, urls }));
                                }
                            }
                            Ok(None) => {
                                if is_current() {
                                    services.toastr.error(unavailable);
                                }
                            }
                            Err(err) => {
                                if is_current() {
                                    services.toastr.error(err.to_string());
                                }
                            }
                        }
                    });
                }
                "guide" => {
                    let mut next_selected = (*selected_channel_id).clone();
                    let next_rev = select_guide_channel_state(
                        &mut next_selected,
                        &mut guide_revision_counter.borrow_mut(),
                        &status.id,
                    );
                    selected_channel_id.set(next_selected);
                    guide_since.set(None);
                    guide_since_stack.borrow_mut().clear();
                    *guide_anchor.borrow_mut() = None;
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
                            let open_id = {
                                let mut counter = edit_open_counter.borrow_mut();
                                *counter += 1;
                                *counter
                            };
                            edit_reload_pending.set(None);
                            edit_target.set(Some(EditChannelTarget {
                                input_name: status.input_name.clone(),
                                original_channel_name: status.name.clone(),
                                directories,
                                channel,
                                siblings,
                                open_id,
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
        let edit_reload_pending = edit_reload_pending.clone();
        let edit_open_id_ref = edit_open_id_ref.clone();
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
            // A save whose reload failed already landed on the
            // server: resending the draft would only conflict
            // with it. The notice retry reloads instead.
            if (*edit_reload_pending).is_some() {
                return;
            }
            let Some(target) = (*edit_target).clone() else {
                return;
            };
            let app_config = config_ctx.as_ref().and_then(|c| c.config.as_ref());
            let (next_edit_target, prepared) =
                prepare_channel_edit_save(&target, app_config.map(|cfg| &cfg.sources), updated);
            let next_sources = match prepared {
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
            let edit_reload_pending = edit_reload_pending.clone();
            let edit_open_id_ref = edit_open_id_ref.clone();
            let guide_revision = guide_revision.clone();
            let guide_revision_counter = guide_revision_counter.clone();
            let refresh_statuses = refresh_statuses.clone();
            let success_msg = translate.t("MESSAGES.SAVE.SOURCES_CONFIG.SUCCESS");
            let submitted_open_id = target.open_id;
            edit_saving.set(true);
            yew::platform::spawn_local(async move {
                match services.config.save_sources(next_sources, revision.clone()).await {
                    Ok(saved_revision) => {
                        let (reloaded_config, _api_proxy_config) = services.config.get_server_config().await;
                        let reloaded_revision =
                            reloaded_config.as_ref().and_then(|cfg| services.config.sources_revision_for(cfg));
                        if edit_save_reload_failed(
                            saved_revision.as_deref(),
                            revision.as_deref(),
                            reloaded_revision.as_deref(),
                        ) {
                            // The save landed but the reload kept
                            // the cached config: stay open with the
                            // retry notice instead of closing as a
                            // plain success on a stale revision.
                            edit_reload_pending.set(Some(EditReloadPending {
                                open_id: submitted_open_id,
                                submitted_revision: revision,
                                saved_revision,
                            }));
                        } else {
                            services.toastr.success(success_msg);
                            // Close only the exact draft that was
                            // submitted: a completion landing after
                            // the operator moved on must not dismiss
                            // a dialog opened in the meantime.
                            if edit_save_should_close(*edit_open_id_ref.borrow(), submitted_open_id) {
                                edit_target.set(None);
                            }
                        }
                        refresh_statuses.emit(false);
                        bump_guide_revision(&guide_revision_counter, &guide_revision);
                    }
                    Err(err) => services.toastr.error(err.to_string()),
                }
                edit_saving.set(false);
            });
        })
    };

    let on_edit_reload_retry = {
        let services = services.clone();
        let edit_target = edit_target.clone();
        let edit_reload_pending = edit_reload_pending.clone();
        let edit_reload_retrying = edit_reload_retrying.clone();
        let edit_open_id_ref = edit_open_id_ref.clone();
        let edit_pending_open_id_ref = edit_pending_open_id_ref.clone();
        let guide_revision = guide_revision.clone();
        let guide_revision_counter = guide_revision_counter.clone();
        let refresh_statuses = refresh_statuses.clone();
        let translate = translate.clone();
        Callback::from(move |()| {
            if *edit_reload_retrying {
                return;
            }
            let Some(pending) = (*edit_reload_pending).clone() else {
                return;
            };
            let services = services.clone();
            let edit_target = edit_target.clone();
            let edit_reload_pending = edit_reload_pending.clone();
            let edit_reload_retrying = edit_reload_retrying.clone();
            let edit_open_id_ref = edit_open_id_ref.clone();
            let edit_pending_open_id_ref = edit_pending_open_id_ref.clone();
            let guide_revision = guide_revision.clone();
            let guide_revision_counter = guide_revision_counter.clone();
            let refresh_statuses = refresh_statuses.clone();
            let success_msg = translate.t("MESSAGES.SAVE.SOURCES_CONFIG.SUCCESS");
            let reload_failed_msg = translate.t("MESSAGES.TV_CHANNEL_SAVE_RELOAD_FAILED");
            edit_reload_retrying.set(true);
            yew::platform::spawn_local(async move {
                let (reloaded_config, _api_proxy_config) = services.config.get_server_config().await;
                let reloaded_revision =
                    reloaded_config.as_ref().and_then(|cfg| services.config.sources_revision_for(cfg));
                edit_reload_retrying.set(false);
                if edit_save_reload_failed(
                    pending.saved_revision.as_deref(),
                    pending.submitted_revision.as_deref(),
                    reloaded_revision.as_deref(),
                ) {
                    services.toastr.warning(reload_failed_msg);
                } else {
                    // Clear only this retry's own pending entry:
                    // a newer dialog may own the pending slot now.
                    if *edit_pending_open_id_ref.borrow() == Some(pending.open_id) {
                        edit_reload_pending.set(None);
                    }
                    services.toastr.success(success_msg);
                    if edit_save_should_close(*edit_open_id_ref.borrow(), pending.open_id) {
                        edit_target.set(None);
                    }
                    refresh_statuses.emit(false);
                    bump_guide_revision(&guide_revision_counter, &guide_revision);
                }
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
        let edit_saving_close = edit_saving.clone();
        let edit_reload_pending_close = edit_reload_pending.clone();
        let edit_reload_retrying_close = edit_reload_retrying.clone();
        let live_siblings = config_ctx
            .as_ref()
            .and_then(|ctx| ctx.config.as_ref())
            .map_or_else(|| target.siblings.clone(), |cfg| live_edit_siblings(&cfg.sources, &target));
        html! {
            <TvChannelDialog
                initial={Some(target.channel)}
                siblings={live_siblings}
                directories={target.directories}
                saving={*edit_saving}
                reload_failed={(*edit_reload_pending)
                    .as_ref()
                    .is_some_and(|pending| pending.open_id == target.open_id)}
                reload_retrying={*edit_reload_retrying}
                on_reload_retry={on_edit_reload_retry.clone()}
                on_save={on_edit_save}
                on_close={Callback::from(move |()| {
                    // While a save or a reload retry runs the
                    // dialog stays open: its completion closes the
                    // submitted draft, and a dismissal in between
                    // must not strand it or dismiss a newer dialog.
                    if !*edit_saving_close && !*edit_reload_retrying_close {
                        edit_reload_pending_close.set(None);
                        edit_target_close.set(None);
                    }
                })}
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

    // Paging stays disabled until the displayed page belongs to
    // the selected channel and the requested window, so paging
    // never applies a cursor from another channel or window to
    // the new selection.
    let guide_matches_selection =
        guide_page_matches_selection(guide_page.as_ref(), selected_channel_id.as_deref(), *guide_hours, *guide_loading);
    let guide_has_next = guide_matches_selection
        && guide_page.as_ref().is_some_and(|page| can_next_page(page.offset, page.items.len(), page.total));
    let guide_has_prev = guide_matches_selection && !guide_since_stack.borrow().is_empty();
    let on_guide_next = {
        let guide_since = guide_since.clone();
        let guide_since_stack = guide_since_stack.clone();
        let guide_page = guide_page.clone();
        let guide_hours_next = guide_hours.clone();
        let guide_loading_next = guide_loading.clone();
        let selected_channel_id_next = selected_channel_id.clone();
        Callback::from(move |()| {
            if *guide_loading_next {
                return;
            }
            let Some(page) = (*guide_page).clone() else { return };
            if Some(page.channel_id.as_str()) != selected_channel_id_next.as_deref()
                || page.window_hours != *guide_hours_next
            {
                return;
            }
            let Some(last) = page.items.last() else { return };
            guide_since_stack.borrow_mut().push(*guide_since);
            guide_since.set(Some(last.stop_utc_ms));
        })
    };
    let on_guide_prev = {
        let guide_since = guide_since.clone();
        let guide_since_stack = guide_since_stack.clone();
        let guide_page = guide_page.clone();
        let guide_hours_prev = guide_hours.clone();
        let guide_loading_prev = guide_loading.clone();
        let selected_channel_id_prev = selected_channel_id.clone();
        Callback::from(move |()| {
            if *guide_loading_prev {
                return;
            }
            let Some(page) = (*guide_page).clone() else { return };
            if Some(page.channel_id.as_str()) != selected_channel_id_prev.as_deref()
                || page.window_hours != *guide_hours_prev
            {
                return;
            }
            if let Some(previous) = guide_since_stack.borrow_mut().pop() {
                guide_since.set(previous);
            }
        })
    };
    let on_guide_hours = {
        let guide_hours = guide_hours.clone();
        let guide_since = guide_since.clone();
        let guide_since_stack = guide_since_stack.clone();
        let guide_anchor = guide_anchor.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| {
            if let DropDownSelection::Single(val) = selection {
                if let Ok(hours) = val.parse::<u64>() {
                    guide_hours.set(hours);
                    guide_since.set(None);
                    guide_since_stack.borrow_mut().clear();
                    *guide_anchor.borrow_mut() = None;
                }
            }
        })
    };
    // The LIVE marker follows server time from the last page,
    // advanced by monotonic elapsed time; the status poll
    // rerenders advance it between page fetches.
    let now_utc_ms = guide_now_utc_ms(*guide_clock, monotonic_now_ms());
    let guide_panel = render_guide_panel(
        &translate,
        &guide_page,
        *guide_loading,
        hours_options,
        on_guide_hours,
        guide_has_prev,
        guide_has_next,
        on_guide_prev,
        on_guide_next,
        now_utc_ms,
    );

    html! {
        <div class="tp__tv-channels tp__list-view">
            <div class="tp__list-view__title-row">
                <Breadcrumbs items={Rc::new(vec![translate.t("LABEL.TV_CHANNELS")])} />
                <div class="tp__toolbar">
                    <TextButton
                        class="primary"
                        name="refresh_tv_channels"
                        icon="Refresh"
                        title={translate.t("LABEL.REFRESH")}
                        onclick={Callback::from({ let guide_revision = guide_revision.clone(); let guide_revision_counter = guide_revision_counter.clone(); let guide_since = guide_since.clone(); let guide_since_stack = guide_since_stack.clone(); let guide_anchor = guide_anchor.clone(); move |_| {
                            refresh_statuses.emit(true);
                            guide_since.set(None);
                            guide_since_stack.borrow_mut().clear();
                            *guide_anchor.borrow_mut() = None;
                            bump_guide_revision(&guide_revision_counter, &guide_revision);
                        } })}
                    />
                </div>
            </div>
            <div class="tp__tv-channels__content">
                <Card class="tp__tv-channels__table-card">
                    { if channels.is_empty() && !*loading {
                        html! {
                            <NoContent
                                text={translate.t("MESSAGES.EMPTY_STATE.TV_CHANNELS_TITLE")}
                                hint={translate.t("MESSAGES.EMPTY_STATE.TV_CHANNELS_HINT")}
                            />
                        }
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

#[allow(clippy::too_many_arguments)]
fn render_guide_panel(
    translate: &YewI18n,
    guide_page: &Option<TvChannelGuidePageDto>,
    guide_loading: bool,
    hours_options: Rc<Vec<DropDownOption>>,
    on_hours_select: Callback<(String, DropDownSelection)>,
    has_prev: bool,
    has_next: bool,
    on_prev_page: Callback<()>,
    on_next_page: Callback<()>,
    now_utc_ms: u64,
) -> Html {
    let (title_suffix, bounds_text) = if let Some(page) = guide_page {
        let bounds = guide_page_bounds(page.offset, page.items.len(), page.total)
            .map_or_else(|| format!("0 / {}", page.total), |(s, e)| format!("{s}-{e} / {}", page.total));
        (format!(" - {}", page.channel_name), bounds)
    } else {
        (String::new(), String::new())
    };

    let on_prev = {
        let on_prev_page = on_prev_page.clone();
        Callback::from(move |_| {
            if has_prev {
                on_prev_page.emit(());
            }
        })
    };
    let on_next = {
        let on_next_page = on_next_page.clone();
        Callback::from(move |_| {
            if has_next {
                on_next_page.emit(());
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
                        hint={translate.t("LABEL.PREVIOUS_PAGE")}
                        aria_label={translate.t("LABEL.PREVIOUS_PAGE")}
                        aria_disabled={Some(!has_prev)}
                        class={if has_prev { "" } else { "disabled" }}
                        onclick={on_prev}
                    />
                    <IconButton
                        name="tv_guide_next"
                        icon="ChevronRight"
                        hint={translate.t("LABEL.NEXT_PAGE")}
                        aria_label={translate.t("LABEL.NEXT_PAGE")}
                        aria_disabled={Some(!has_next)}
                        class={if has_next { "" } else { "disabled" }}
                        onclick={on_next}
                    />
                </div>
            </div>
            <div class="tp__tv-guide__timeline">
                { match guide_page {
                    None if guide_loading => html! { <div class="tp__tv-guide__empty">{ "..." }</div> },
                    None => html! { <NoContent text={translate.t("MESSAGES.EMPTY_STATE.TV_GUIDE_TITLE")} /> },
                    Some(page) if page.items.is_empty() => html! { <NoContent text={translate.t("LABEL.NO_CONTENT")} /> },
                    Some(page) => page.items.iter().map(|item| {
                        // The LIVE marker follows the clock, not the
                        // fetch time: the status poll rerenders this
                        // panel, so the marker moves on as playout
                        // advances without refetching or repaging.
                        let is_current = guide_item_is_current(item.start_utc_ms, item.stop_utc_ms, now_utc_ms);
                        let row_cls = classes!("tp__tv-guide__item", is_current.then_some("tp__tv-guide__item--current"));
                        html! {
                            <div class={row_cls}>
                                <span class="tp__tv-guide__time">{ format_guide_item_time(item.start_utc_ms, item.stop_utc_ms) }</span>
                                <span class="tp__tv-guide__title">{ &item.title }</span>
                                { if is_current {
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
        assert!(can_next_page(0, 20, 45));

        assert_eq!(guide_page_bounds(40, 5, 45), Some((41, 45)));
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
                collection: TvCollectionDto { filter: Some("Group ~ \"A\"".to_string()), t_filter: None },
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
        let mut counter = 5u32;
        let rev = select_guide_channel_state(&mut selected, &mut counter, "ch-1");
        assert_eq!(selected.as_deref(), Some("ch-1"));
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
        let target = EditChannelTarget {
            input_name: "tv_in".to_string(),
            original_channel_name: "One".to_string(),
            channel: TvChannelDto { name: "One".intern(), ..TvChannelDto::default() },
            siblings: Vec::new(),
            directories: Vec::new(),
            open_id: 1,
        };
        let updated = TvChannelDto { name: "DraftName".intern(), ..TvChannelDto::default() };
        let empty = SourcesConfigDto::default();
        // The stale-revision prepare failure is the exact branch the
        // save callback installs: it must hand back the open target
        // so the callback re-installs it and the dialog stays open.
        let (next_target, res) = prepare_channel_edit_save(&target, Some(&empty), updated.clone());
        assert_eq!(res, Err("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION"));
        assert_eq!(next_target, Some(target.clone()), "prepare failure must keep the edit dialog open");

        // A successful prepare also keeps the target installed; the
        // callback clears it only after the async save succeeds.
        let sources = SourcesConfigDto {
            inputs: vec![ConfigInputDto {
                name: "tv_in".intern(),
                input_type: InputType::TvChannel,
                channels: Some(vec![target.channel.clone()]),
                ..ConfigInputDto::default()
            }],
            ..SourcesConfigDto::default()
        };
        let (next_target, res) = prepare_channel_edit_save(&target, Some(&sources), updated);
        assert_eq!(next_target, Some(target));
        let saved_name = res
            .ok()
            .and_then(|saved| saved.inputs.into_iter().next())
            .and_then(|input| input.channels)
            .and_then(|channels| channels.into_iter().next())
            .map(|channel| channel.name);
        assert_eq!(saved_name.as_deref(), Some("DraftName"));
    }

    #[test]
    fn prepare_channel_save_rejects_overwriting_channel_modified_under_newer_revision() {
        let opened_channel = TvChannelDto { name: "One".intern(), number: Some(1), ..TvChannelDto::default() };
        let server_channel = TvChannelDto { name: "One".intern(), number: Some(99), ..TvChannelDto::default() };
        let other_channel = TvChannelDto { name: "Two".intern(), number: Some(2), ..TvChannelDto::default() };
        let mut input = ConfigInputDto::new_with_type(InputType::TvChannel);
        input.name = "tv_in".intern();
        input.channels = Some(vec![server_channel, other_channel]);
        let latest_sources = SourcesConfigDto { inputs: vec![input], ..SourcesConfigDto::default() };
        let updated = TvChannelDto { name: "One".intern(), number: Some(2), ..TvChannelDto::default() };
        assert!(
            opened_channel != latest_sources.inputs[0].channels.as_ref().unwrap()[0],
            "server channel changed since open"
        );
        let target = EditChannelTarget {
            input_name: "tv_in".to_string(),
            original_channel_name: "One".to_string(),
            channel: opened_channel,
            siblings: Vec::new(),
            directories: Vec::new(),
            open_id: 1,
        };
        let (next_target, res) = prepare_channel_edit_save(&target, Some(&latest_sources), updated.clone());
        assert_eq!(res, Err("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION"));
        assert_eq!(next_target, Some(target.clone()), "the stale draft stays open for the operator");

        // An unchanged channel still applies to the latest
        // sources, preserving the other channel's newer edit.
        let mut fresh_sources = latest_sources.clone();
        fresh_sources.inputs[0].channels.as_mut().unwrap()[0].number = Some(1);
        fresh_sources.inputs[0].channels.as_mut().unwrap()[1].number = Some(22);
        let (_, res) = prepare_channel_edit_save(&target, Some(&fresh_sources), updated);
        let saved = res.expect("unchanged channel saves onto latest sources");
        let channels = saved.inputs[0].channels.as_ref().unwrap();
        assert_eq!(channels[0].number, Some(2));
        assert_eq!(channels[1].number, Some(22), "another channel's newer edit is preserved");
    }

    #[test]
    fn status_poll_slot_skips_ticks_while_a_slow_poll_runs() {
        let mut in_flight = None;
        assert!(begin_status_poll(&mut in_flight, 1));
        assert!(!begin_status_poll(&mut in_flight, 2), "a tick during a slow poll must be skipped");
        assert_eq!(in_flight, Some(1));
        finish_status_poll(&mut in_flight, 2);
        assert_eq!(in_flight, Some(1), "a superseded generation must not release the slot");
        finish_status_poll(&mut in_flight, 1);
        assert_eq!(in_flight, None);
        assert!(begin_status_poll(&mut in_flight, 3), "the next tick polls again after completion");
    }

    #[test]
    fn status_refresh_selection_falls_back_to_first_channel_only_when_current_disappears() {
        let list = vec![status("ch-a", "A"), status("ch-b", "B")];
        assert_eq!(
            selection_after_status_refresh(&Some("ch-b".to_string()), &list),
            Some("ch-b".to_string()),
            "a retained channel keeps its page and selection"
        );
        assert_eq!(selection_after_status_refresh(&Some("ch-gone".to_string()), &list), Some("ch-a".to_string()));
        assert_eq!(selection_after_status_refresh(&None, &list), Some("ch-a".to_string()));
        assert_eq!(selection_after_status_refresh(&Some("ch-a".to_string()), &[]), None);
    }

    #[test]
    fn preview_completion_opens_only_while_the_view_is_active() {
        assert!(preview_completion_should_open(true, true));
        assert!(!preview_completion_should_open(false, true));
        assert!(!preview_completion_should_open(true, false), "a superseded preview must not open");
        assert!(!preview_completion_should_open(false, false));
    }

    #[test]
    fn manual_refresh_supersedes_a_stalled_poll_but_ticks_never_do() {
        assert!(status_poll_should_supersede(true, true));
        assert!(!status_poll_should_supersede(true, false), "interval ticks keep skipping a slow poll");
        assert!(!status_poll_should_supersede(false, true));
        // The supersede sequence: invalidate the stalled
        // generation, release the slot, claim it for the fresh
        // poll; the stalled completion then cannot release it.
        let mut in_flight = Some(1u64);
        let mut generation = 1u64;
        if status_poll_should_supersede(in_flight.is_some(), true) {
            generation += 1;
            in_flight = None;
        }
        generation += 1;
        assert!(begin_status_poll(&mut in_flight, generation));
        finish_status_poll(&mut in_flight, 1);
        assert_eq!(in_flight, Some(generation), "the stalled poll must not release the fresh poll's slot");
        assert!(!generation_is_current(1, generation), "the stalled result is fenced out");
    }

    fn guide_page(channel_id: &str, window_hours: u64) -> TvChannelGuidePageDto {
        TvChannelGuidePageDto {
            channel_id: channel_id.to_string(),
            channel_name: "A".to_string(),
            time_zone: None,
            now_utc_ms: 0,
            window_hours,
            offset: 20,
            limit: 20,
            total: 45,
            items: vec![],
        }
    }

    #[test]
    fn guide_error_keeps_only_the_requested_channels_page() {
        let page = guide_page("ch-a", 12);
        assert_eq!(
            guide_page_after_error(Some(page.clone()), "ch-a", 12).map(|kept| kept.channel_id),
            Some("ch-a".to_string()),
            "the last successful page of the channel survives a failed fetch"
        );
        assert_eq!(
            guide_page_after_error(Some(page.clone()), "ch-b", 12),
            None,
            "another channel's page never survives"
        );
        assert_eq!(
            guide_page_after_error(Some(page), "ch-a", 6),
            None,
            "a page of another window never survives: its cursor is invalid under the requested window"
        );
        assert_eq!(guide_page_after_error(None, "ch-a", 12), None);
    }

    #[test]
    fn guide_paging_requires_the_selected_channel_and_window() {
        let page = guide_page("ch-a", 6);
        assert!(guide_page_matches_selection(Some(&page), Some("ch-a"), 6, false));
        assert!(
            !guide_page_matches_selection(Some(&page), Some("ch-a"), 48, false),
            "a 48h cursor must not page under a 6h window"
        );
        assert!(!guide_page_matches_selection(Some(&page), Some("ch-b"), 6, false));
        assert!(!guide_page_matches_selection(Some(&page), None, 6, false));
        assert!(!guide_page_matches_selection(None, Some("ch-a"), 6, false));
        assert!(!guide_page_matches_selection(Some(&page), Some("ch-a"), 6, true), "no paging while loading");
    }

    #[test]
    fn guide_now_advances_server_time_by_monotonic_elapsed_only() {
        let anchor = GuideClockAnchor { server_now_utc_ms: 1_000_000, received_at_ms: 500.0 };
        assert_eq!(guide_now_utc_ms(Some(anchor), 500.0), 1_000_000);
        assert_eq!(guide_now_utc_ms(Some(anchor), 3_500.0), 1_003_000);
        assert_eq!(
            guide_now_utc_ms(Some(anchor), 400.0),
            1_000_000,
            "a reading before receipt clamps elapsed time to zero"
        );
        assert_eq!(guide_now_utc_ms(Some(anchor), 2_000.9), 1_001_500);
        assert_eq!(guide_now_utc_ms(None, 3_500.0), 0);
        let max_anchor = GuideClockAnchor { server_now_utc_ms: u64::MAX - 10, received_at_ms: 0.0 };
        assert_eq!(guide_now_utc_ms(Some(max_anchor), 100.0), u64::MAX);
        // A later page resyncs the anchor to its own server time.
        let resynced = GuideClockAnchor { server_now_utc_ms: 2_000_000, received_at_ms: 10_000.0 };
        assert_eq!(guide_now_utc_ms(Some(resynced), 11_000.0), 2_001_000);
    }

    #[test]
    fn save_reload_failed_unless_the_reload_is_fresh() {
        assert!(!edit_save_reload_failed(Some("rev-2"), Some("rev-1"), Some("rev-2")));
        assert!(
            !edit_save_reload_failed(Some("rev-2"), Some("rev-1"), Some("rev-3")),
            "a newer revision from another edit is a fresh reload"
        );
        assert!(
            edit_save_reload_failed(Some("rev-2"), Some("rev-1"), Some("rev-1")),
            "the cached fallback keeps the submitted revision"
        );
        assert!(
            !edit_save_reload_failed(Some("rev-1"), Some("rev-1"), Some("rev-1")),
            "an unchanged revision still counts as delivered"
        );
        assert!(edit_save_reload_failed(Some("rev-2"), Some("rev-1"), None));
        assert!(!edit_save_reload_failed(None, Some("rev-1"), Some("rev-2")));
        assert!(edit_save_reload_failed(None, Some("rev-1"), Some("rev-1")));
        assert!(edit_save_reload_failed(None, Some("rev-1"), None));
    }

    #[test]
    fn channel_actions_aria_label_names_the_channel() {
        assert_eq!(channel_actions_aria_label("Actions", "Alpha"), "Actions: Alpha");
        assert_eq!(channel_actions_aria_label("Aktionen", "Beta Kanal"), "Aktionen: Beta Kanal");
    }

    #[test]
    fn live_siblings_reflect_changes_made_while_the_dialog_is_open() {
        let ch_b = TvChannelDto { name: "B".intern(), number: Some(2), schedule: vec![], ..TvChannelDto::default() };
        let mut input = ConfigInputDto::new_with_type(InputType::TvChannel);
        input.name = "tv_in".intern();
        input.channels = Some(vec![
            TvChannelDto { name: "A".intern(), number: Some(1), schedule: vec![], ..TvChannelDto::default() },
            ch_b,
        ]);
        let mut sources = SourcesConfigDto { inputs: vec![input], ..SourcesConfigDto::default() };
        let target = EditChannelTarget {
            input_name: "tv_in".to_string(),
            original_channel_name: "A".to_string(),
            directories: vec![],
            channel: TvChannelDto::default(),
            siblings: vec![TvChannelDto {
                name: "B".intern(),
                number: Some(2),
                schedule: vec![],
                ..TvChannelDto::default()
            }],
            open_id: 1,
        };
        // Another administrator renumbers B while A's dialog is
        // open: validation must see the current number.
        sources.inputs[0].channels.as_mut().unwrap()[1].number = Some(3);
        let siblings = live_edit_siblings(&sources, &target);
        assert_eq!(siblings.len(), 1);
        assert_eq!(siblings[0].number, Some(3), "the live sibling list carries the newer edit");
        // A channel that no longer resolves falls back to the
        // snapshot taken at open.
        sources.inputs[0].channels.as_mut().unwrap().remove(0);
        assert_eq!(live_edit_siblings(&sources, &target), target.siblings);
    }

    #[test]
    fn edit_save_completion_closes_only_the_submitted_draft() {
        assert!(edit_save_should_close(Some(7), 7));
        assert!(!edit_save_should_close(Some(8), 7), "a newer dialog must not be closed by an older save");
        assert!(!edit_save_should_close(None, 7), "a cancelled dialog is already closed");
    }

    #[test]
    fn guide_current_marker_uses_start_inclusive_stop_exclusive_bounds() {
        assert!(guide_item_is_current(1_000, 2_000, 1_000));
        assert!(guide_item_is_current(1_000, 2_000, 1_999));
        assert!(!guide_item_is_current(1_000, 2_000, 2_000));
        assert!(!guide_item_is_current(1_000, 2_000, 999));
    }
}
