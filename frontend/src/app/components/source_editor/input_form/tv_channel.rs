use super::{common::CommonInputForm, library::render_directories_field, ConfigInputFormAction, ConfigInputFormState};
use crate::{
    app::{
        components::{
            input::Input,
            menu_item::MenuItem,
            number_input::NumberInput,
            pointer_reorder::{move_item, use_pointer_reorder},
            popup_menu::PopupMenu,
            AppIcon, ContentDialog, DropDownOption, DropDownSelection, FieldLabel, FilterInput, IconButton, Select,
            Table, TableColumn, TableColumnLabel, TableDefinition, TextButton,
        },
        context::ConfigContext,
    },
    config_field_child,
    hooks::use_service_context,
    i18n::{use_translation, YewI18n},
    model::{DialogAction, DialogActions, DialogResult},
};
use gloo_timers::callback::Timeout;
use shared::{
    foundation::get_filter,
    model::{
        is_valid_tv_time_zone, parse_tv_fixed_start, PatternTemplate, TvChannelDto, TvFillerDto, TvHwaccel, TvIdle,
        TvOrder, TvProfileDto, TvResolution, TvScheduleItemDto, TvScheduleModeDto, TvScheduleModeSimple,
        TvScheduleStartDto, TvScheduleStartSimple, TvSlate, TV_CHANNEL_NUMBER_MAX,
    },
    utils::{get_trimmed_string, Internable},
};
use std::{collections::HashMap, rc::Rc};
use web_sys::Element;
use yew::prelude::*;

const SCHEDULE_ROW_ATTR: &str = "data-tv-schedule-id";
const FILLER_PREVIEW_KEY: &str = "__filler__";
const FILTER_PREVIEW_DEBOUNCE_MS: u32 = 280;

const LABEL_TV_CHANNELS: &str = "LABEL.TV_CHANNELS";
const LABEL_ADD_CHANNEL: &str = "LABEL.ADD_TV_CHANNEL";
const LABEL_EDIT_CHANNEL: &str = "LABEL.EDIT_TV_CHANNEL";

/// Client-side row wrapper carrying a stable key for drag reordering
/// and live filter count state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScheduleRowDraft {
    pub id: String,
    pub item: TvScheduleItemDto,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScheduleModeKind {
    One,
    Multiple,
    Duration,
    Flood,
}

impl ScheduleModeKind {
    pub fn from_mode(mode: TvScheduleModeDto) -> Self {
        match mode {
            TvScheduleModeDto::Simple(TvScheduleModeSimple::One) => Self::One,
            TvScheduleModeDto::Multiple { .. } => Self::Multiple,
            TvScheduleModeDto::Duration { .. } => Self::Duration,
            TvScheduleModeDto::Simple(TvScheduleModeSimple::Flood) => Self::Flood,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::One => "one",
            Self::Multiple => "multiple",
            Self::Duration => "duration",
            Self::Flood => "flood",
        }
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Self::One => "LABEL.TV_CHANNEL_MODE_ONE",
            Self::Multiple => "LABEL.TV_CHANNEL_MODE_MULTIPLE",
            Self::Duration => "LABEL.TV_CHANNEL_MODE_DURATION",
            Self::Flood => "LABEL.TV_CHANNEL_MODE_FLOOD",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScheduleStartKind {
    Dynamic,
    Fixed,
}

impl ScheduleStartKind {
    pub fn from_start(start: &TvScheduleStartDto) -> Self {
        match start {
            TvScheduleStartDto::Simple(TvScheduleStartSimple::Dynamic) => Self::Dynamic,
            TvScheduleStartDto::Fixed { .. } => Self::Fixed,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dynamic => "dynamic",
            Self::Fixed => "fixed",
        }
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Self::Dynamic => "LABEL.TV_CHANNEL_START_DYNAMIC",
            Self::Fixed => "LABEL.TV_CHANNEL_START_FIXED",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum FilterPreviewState {
    Loading,
    Count(usize),
    Invalid,
    Unavailable,
}

pub(crate) fn default_schedule_item() -> TvScheduleItemDto { TvScheduleItemDto::default() }

pub(crate) fn rows_from_schedule(schedule: &[TvScheduleItemDto]) -> Vec<ScheduleRowDraft> {
    if schedule.is_empty() {
        return vec![ScheduleRowDraft { id: "sched-1".to_string(), item: default_schedule_item() }];
    }
    schedule
        .iter()
        .enumerate()
        .map(|(index, item)| ScheduleRowDraft { id: format!("sched-{}", index + 1), item: item.clone() })
        .collect()
}

pub(crate) fn next_schedule_row_id(rows: &[ScheduleRowDraft]) -> String {
    let mut max_num = 0usize;
    for row in rows {
        if let Some(suffix) = row.id.strip_prefix("sched-") {
            if let Ok(parsed) = suffix.parse::<usize>() {
                max_num = max_num.max(parsed);
            }
        }
    }
    format!("sched-{}", max_num + 1)
}

pub(crate) fn reorder_schedule_rows(rows: &[ScheduleRowDraft], new_order: &[String]) -> Option<Vec<ScheduleRowDraft>> {
    if rows.len() != new_order.len() {
        return None;
    }
    let mut lookup: HashMap<&str, &ScheduleRowDraft> = rows.iter().map(|row| (row.id.as_str(), row)).collect();
    let mut reordered = Vec::with_capacity(rows.len());
    for id in new_order {
        let row = lookup.remove(id.as_str())?;
        reordered.push(row.clone());
    }
    Some(reordered)
}

pub(crate) fn move_schedule_row(rows: &[ScheduleRowDraft], from: usize, to: usize) -> Option<Vec<ScheduleRowDraft>> {
    let ids: Vec<String> = rows.iter().map(|row| row.id.clone()).collect();
    let next_ids = move_item(&ids, from, to)?;
    reorder_schedule_rows(rows, &next_ids)
}

pub fn normalize_channel(channel: &TvChannelDto) -> TvChannelDto {
    let schedule = channel
        .schedule
        .iter()
        .map(|item| {
            let mut next = item.clone();
            next.collection.filter = get_trimmed_string(next.collection.filter.as_deref());
            if let TvScheduleStartDto::Fixed { fixed } = &mut next.start {
                *fixed = fixed.trim().to_string();
            }
            next
        })
        .collect();

    let filler = channel.filler.as_ref().and_then(|filler| {
        let filter = get_trimmed_string(filler.filter.as_deref());
        if filter.is_none() && filler.slate == TvSlate::ErrorSlate {
            None
        } else {
            Some(TvFillerDto { filter, t_filter: None, slate: filler.slate })
        }
    });

    let profile = channel.profile.as_ref().and_then(|profile| {
        if *profile == TvProfileDto::default() {
            None
        } else {
            Some(profile.clone())
        }
    });

    TvChannelDto {
        name: channel.name.trim().intern(),
        number: channel.number,
        logo: get_trimmed_string(channel.logo.as_deref()),
        time_zone: get_trimmed_string(channel.time_zone.as_deref()),
        schedule,
        filler,
        idle: channel.idle,
        profile,
        hwaccel: channel.hwaccel,
    }
}

/// Whether a draft edit may run. While a save is in flight
/// the submitted snapshot is frozen: the disabled fieldset
/// covers native controls only, so filter editors, dropdown
/// popups, and drag handles need this guard on their callbacks
/// or their edits land after submit and are then discarded.
pub(crate) fn draft_edit_allowed(saving: bool) -> bool { !saving }

/// Whether the channel draft stays locked: a save in flight, a finished
/// save whose reload failed, or a reload retry. An edit made during the
/// lock would close unsaved when the retry succeeds.
pub(crate) fn draft_locked(saving: bool, reload_failed: bool, reload_retrying: bool) -> bool {
    saving || reload_failed || reload_retrying
}

/// The draft value for one number input event. Empty or
/// out-of-range text stores `0`, so submit validation rejects
/// it instead of silently keeping or clamping the old value.
pub(crate) fn u32_from_input(value: Option<i64>) -> u32 {
    value.and_then(|value| u32::try_from(value).ok()).unwrap_or(0)
}

/// The draft channel number for one unsigned input event, plus
/// whether the text was invalid. Blank clears the number and is
/// not invalid; a value past the u32 range is invalid and must
/// block the save instead of silently clearing the number.
pub(crate) fn channel_number_from_u64_input(value: Option<u64>) -> (Option<u32>, bool) {
    match value {
        None => (None, false),
        Some(value) => u32::try_from(value).map_or((None, true), |number| (Some(number), false)),
    }
}

pub fn validate_channel(
    channel: &TvChannelDto,
    others: &[TvChannelDto],
    templates: Option<&[PatternTemplate]>,
) -> Option<&'static str> {
    let normalized = normalize_channel(channel);
    if normalized.name.is_empty() {
        return Some("LABEL.TV_CHANNEL_VALIDATION_NAME_REQUIRED");
    }
    if others.iter().any(|other| other.name.trim().to_lowercase() == normalized.name.to_lowercase().as_str()) {
        return Some("LABEL.TV_CHANNEL_VALIDATION_NAME_DUPLICATE");
    }
    if let Some(number) = normalized.number {
        if number == 0 {
            return Some("LABEL.TV_CHANNEL_VALIDATION_NUMBER_MIN");
        }
        if number > TV_CHANNEL_NUMBER_MAX {
            return Some("LABEL.TV_CHANNEL_VALIDATION_NUMBER_MAX");
        }
        if others.iter().any(|other| other.number == Some(number)) {
            return Some("LABEL.TV_CHANNEL_VALIDATION_NUMBER_DUPLICATE");
        }
    }
    if let Some(tz) = normalized.time_zone.as_deref() {
        if !is_valid_tv_time_zone(tz) {
            return Some("LABEL.TV_CHANNEL_VALIDATION_TIME_ZONE_INVALID");
        }
    }
    if normalized.schedule.is_empty() {
        return Some("LABEL.TV_CHANNEL_VALIDATION_SCHEDULE_REQUIRED");
    }
    for item in &normalized.schedule {
        if let Some(filter) = item.collection.filter.as_deref() {
            if get_filter(filter, templates).is_err() {
                return Some("LABEL.TV_CHANNEL_VALIDATION_FILTER_INVALID");
            }
        }
        match item.mode {
            TvScheduleModeDto::Multiple { multiple: 0 } => {
                return Some("LABEL.TV_CHANNEL_VALIDATION_MODE_COUNT_MIN");
            }
            TvScheduleModeDto::Duration { duration: 0 } => {
                return Some("LABEL.TV_CHANNEL_VALIDATION_MODE_DURATION_MIN");
            }
            _ => {}
        }
        if let TvScheduleStartDto::Fixed { fixed } = &item.start {
            if parse_tv_fixed_start(fixed).is_none() {
                return Some("LABEL.TV_CHANNEL_VALIDATION_FIXED_START_INVALID");
            }
        }
    }
    if let Some(filler) = normalized.filler.as_ref() {
        if let Some(filter) = filler.filter.as_deref() {
            if get_filter(filter, templates).is_err() {
                return Some("LABEL.TV_CHANNEL_VALIDATION_FILLER_FILTER_INVALID");
            }
        }
    }
    if let Some(profile) = normalized.profile.as_ref() {
        if profile.video_bitrate_kbps == 0 || profile.audio_bitrate_kbps == 0 {
            return Some("LABEL.TV_CHANNEL_VALIDATION_BITRATE_MIN");
        }
    }
    None
}

fn channels_of(state: &ConfigInputFormState) -> Vec<TvChannelDto> { state.form.channels.clone().unwrap_or_default() }

#[derive(Properties, Clone)]
pub(super) struct TvChannelInputFormProps {
    pub state: UseReducerHandle<ConfigInputFormState>,
    pub allow_write: bool,
}

impl PartialEq for TvChannelInputFormProps {
    fn eq(&self, _other: &Self) -> bool { false }
}

#[component]
pub(super) fn TvChannelInputForm(props: &TvChannelInputFormProps) -> Html {
    let translate = use_translation();
    let config_ctx = use_context::<ConfigContext>();
    let state = props.state.clone();
    let channels = channels_of(&state);

    let dialog_open = use_state(|| false);
    let edit_index = use_state(|| None::<usize>);
    let draft = use_state(TvChannelDto::default);
    let popup_anchor_ref = use_state(|| None::<Element>);
    let popup_is_open = use_state(|| false);
    let selected_row = use_state(|| None::<usize>);

    let headers = use_memo(props.allow_write, |&allow_write| {
        if allow_write {
            vec![
                "",
                "LABEL.NUMBER",
                "LABEL.NAME",
                "LABEL.TV_CHANNEL_SCHEDULE_COUNT",
                "LABEL.TV_CHANNEL_PROFILE",
                "LABEL.TV_CHANNEL_IDLE_POLICY",
            ]
        } else {
            vec![
                "LABEL.NUMBER",
                "LABEL.NAME",
                "LABEL.TV_CHANNEL_SCHEDULE_COUNT",
                "LABEL.TV_CHANNEL_PROFILE",
                "LABEL.TV_CHANNEL_IDLE_POLICY",
            ]
        }
    });

    let columns = use_memo(headers.clone(), |hdrs| {
        hdrs.iter()
            .enumerate()
            .map(|(index, key)| {
                let label = if key.is_empty() {
                    TableColumnLabel::Text("".into())
                } else {
                    TableColumnLabel::TranslationKey((*key).into())
                };
                TableColumn {
                    id: format!("tv_col_{index}").into(),
                    label,
                    default_visible: true,
                    can_hide: false,
                    can_reorder: false,
                    available: true,
                    content: true,
                    sortable: false,
                }
            })
            .collect::<Vec<_>>()
    });

    let handle_popup_close = {
        let popup_is_open = popup_is_open.clone();
        Callback::from(move |()| popup_is_open.set(false))
    };

    let handle_popup_click = {
        let popup_anchor_ref = popup_anchor_ref.clone();
        let popup_is_open = popup_is_open.clone();
        let selected_row = selected_row.clone();
        Callback::from(move |(name, event): (String, MouseEvent)| {
            if let Ok(index) = name.parse::<usize>() {
                selected_row.set(Some(index));
                popup_anchor_ref.set(event.target_dyn_into::<Element>());
                popup_is_open.set(true);
            }
        })
    };

    let render_header_cell = {
        let translate = translate.clone();
        let headers = headers.clone();
        Callback::<usize, Html>::from(move |col| {
            let key = headers.get(col).copied().unwrap_or("");
            if key.is_empty() {
                html! {}
            } else {
                html! { { translate.t(key) } }
            }
        })
    };

    let render_data_cell = {
        let translate = translate.clone();
        let allow_write = props.allow_write;
        let on_popup = handle_popup_click.clone();
        Callback::<(usize, usize, Rc<TvChannelDto>), Html>::from(
            move |(row, col, channel): (usize, usize, Rc<TvChannelDto>)| {
                let logical_col = if allow_write {
                    if col == 0 {
                        return html! {
                            <IconButton name={row.to_string()} icon="Popup" class="tp__icon-button" onclick={on_popup.clone()} />
                        };
                    }
                    col - 1
                } else {
                    col
                };
                match logical_col {
                    0 => html! {
                        { channel.number.map_or_else(|| "-".to_string(), |n| n.to_string()) }
                    },
                    1 => html! { { channel.name.as_ref() } },
                    2 => html! { { channel.schedule.len().to_string() } },
                    3 => {
                        let profile = channel.profile.clone().unwrap_or_default();
                        html! {
                            { format!("{} / {} kbps ({})", profile.resolution, profile.video_bitrate_kbps, channel.hwaccel) }
                        }
                    }
                    4 => html! { { translate.t(idle_label_key(channel.idle)) } },
                    _ => html! {},
                }
            },
        )
    };

    let items = Rc::new(channels.iter().cloned().map(Rc::new).collect::<Vec<_>>());
    let definition = Rc::new(TableDefinition::<TvChannelDto> {
        table_id: "tv_channels".into(),
        columns: Rc::new((*columns).clone()),
        row_key: Callback::from(|(idx, channel): (usize, Rc<TvChannelDto>)| format!("{idx}:{}", channel.name).into()),
        items: Some(items),
        on_sort: Callback::noop(),
        render_header_cell,
        render_data_cell,
    });

    let open_add_dialog = {
        let dialog_open = dialog_open.clone();
        let edit_index = edit_index.clone();
        let draft = draft.clone();
        Callback::from(move |_| {
            edit_index.set(None);
            draft.set(TvChannelDto { schedule: vec![default_schedule_item()], ..TvChannelDto::default() });
            dialog_open.set(true);
        })
    };

    let on_menu_click = {
        let popup_is_open = popup_is_open.clone();
        let selected_row = selected_row.clone();
        let dialog_open = dialog_open.clone();
        let edit_index = edit_index.clone();
        let draft = draft.clone();
        let channels = channels.clone();
        let state = state.clone();
        Callback::from(move |(name, _): (String, MouseEvent)| {
            popup_is_open.set(false);
            let Some(index) = *selected_row else {
                return;
            };
            match name.as_str() {
                "edit" => {
                    if let Some(channel) = channels.get(index) {
                        edit_index.set(Some(index));
                        draft.set(channel.clone());
                        dialog_open.set(true);
                    }
                }
                "delete" if index < channels.len() => {
                    let mut next = channels.clone();
                    next.remove(index);
                    let value = if next.is_empty() { None } else { Some(next) };
                    state.dispatch(ConfigInputFormAction::Channels(value));
                }
                _ => {}
            }
        })
    };

    let on_dialog_save = {
        let dialog_open = dialog_open.clone();
        let edit_index = edit_index.clone();
        let channels = channels.clone();
        let state = state.clone();
        Callback::from(move |saved: TvChannelDto| {
            let mut next = channels.clone();
            if let Some(index) = *edit_index {
                if index < next.len() {
                    next[index] = saved;
                }
            } else {
                next.push(saved);
            }
            state.dispatch(ConfigInputFormAction::Channels(Some(next)));
            dialog_open.set(false);
        })
    };

    let on_dialog_close = {
        let dialog_open = dialog_open.clone();
        Callback::from(move |()| dialog_open.set(false))
    };

    let siblings = {
        let edit_idx = *edit_index;
        channels
            .iter()
            .enumerate()
            .filter_map(|(idx, ch)| (Some(idx) != edit_idx).then_some(ch.clone()))
            .collect::<Vec<_>>()
    };

    let dialog = if *dialog_open {
        html! {
            <TvChannelDialog
                initial={Some((*draft).clone())}
                siblings={siblings}
                directories={state.form.directories.clone()}
                on_save={on_dialog_save}
                on_close={on_dialog_close}
            />
        }
    } else {
        html! {}
    };

    let table_block = html! {
        <>
            { render_directories_field(state.clone(), props.allow_write, &translate, &config_ctx) }
            <div class="tp__form-field tp__form-field__text tp__tv-channels-form">
                <div class="tp__tv-channels-form__header">
                    <FieldLabel label={translate.t(LABEL_TV_CHANNELS)} field_id="TV_CHANNEL.CHANNELS" />
                    { if props.allow_write {
                        html! {
                            <TextButton
                                name="add_tv_channel"
                                icon="Add"
                                title={translate.t(LABEL_ADD_CHANNEL)}
                                class="primary"
                                onclick={open_add_dialog}
                            />
                        }
                    } else {
                        html! {}
                    } }
                </div>
                <div class="tp__form-list">
                    <Table::<TvChannelDto> definition={definition} />
                    <PopupMenu is_open={*popup_is_open} anchor_ref={(*popup_anchor_ref).clone()} on_close={handle_popup_close}>
                        <MenuItem icon="Edit" name="edit" label={translate.t("LABEL.EDIT")} onclick={&on_menu_click} />
                        <hr />
                        <MenuItem icon="Delete" name="delete" label={translate.t("LABEL.DELETE")} class="tp__delete_action" onclick={&on_menu_click} />
                    </PopupMenu>
                </div>
            </div>
            { dialog }
        </>
    };

    html! {
        <CommonInputForm state={state} allow_write={props.allow_write} show_url={false} extra={table_block} />
    }
}

#[derive(Properties, PartialEq, Clone)]
pub(crate) struct TvChannelDialogProps {
    #[prop_or_default]
    pub initial: Option<TvChannelDto>,
    #[prop_or_default]
    pub siblings: Vec<TvChannelDto>,
    #[prop_or_default]
    pub directories: Vec<String>,
    #[prop_or_default]
    pub saving: bool,
    pub on_save: Callback<TvChannelDto>,
    pub on_close: Callback<()>,
    /// The save landed on the server but the config reload
    /// failed: the dialog shows the notice and blocks resends.
    #[prop_or_default]
    pub reload_failed: bool,
    #[prop_or_default]
    pub reload_retrying: bool,
    #[prop_or_default]
    pub on_reload_retry: Callback<()>,
}

#[component]
pub(crate) fn TvChannelDialog(props: &TvChannelDialogProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let config_ctx = use_context::<ConfigContext>();
    // The dialog validates filters with the config templates,
    // like the filter inputs and the backend prepare do.
    let dialog_templates = config_ctx.as_ref().and_then(|c| {
        c.config.as_ref().and_then(|c| {
            c.templates.as_ref().map(|definition| definition.templates.clone()).or_else(|| c.sources.templates.clone())
        })
    });

    let initial_channel = props
        .initial
        .clone()
        .unwrap_or_else(|| TvChannelDto { schedule: vec![default_schedule_item()], ..TvChannelDto::default() });
    let is_edit = !initial_channel.name.is_empty();

    let channel_draft = use_state(|| initial_channel.clone());
    let rows = use_state(|| rows_from_schedule(&initial_channel.schedule));
    let validation_error = use_state(|| None::<String>);
    // Set when the channel number text does not parse: the field
    // restores its last valid text, but the save stays blocked
    // until the next valid or blank input clears this flag.
    let number_invalid = use_state(|| false);

    // The lock covers the save, a pending reload after it, and the
    // reload retry: the draft stays frozen until the dialog closes.
    let saving = draft_locked(props.saving, props.reload_failed, props.reload_retrying);
    let reload_failed = props.reload_failed;

    let previews = use_state(HashMap::<String, FilterPreviewState>::new);
    // Concurrent preview replies merge into this live map; the state
    // above only publishes it, so no reply overwrites another row.
    let previews_live = use_mut_ref(HashMap::<String, FilterPreviewState>::new);
    let preview_generations = use_mut_ref(HashMap::<String, u64>::new);
    let preview_timers = use_mut_ref(HashMap::<String, Timeout>::new);

    let trigger_filter_preview = {
        let services = services.clone();
        let previews = previews.clone();
        let previews_live = previews_live.clone();
        let preview_generations = preview_generations.clone();
        let preview_timers = preview_timers.clone();
        let directories = props.directories.clone();
        Callback::from(move |(key, filter, delay_ms): (String, Option<String>, u32)| {
            if !draft_edit_allowed(saving) {
                return;
            }
            let gen = {
                let mut gens = preview_generations.borrow_mut();
                let next = gens.get(&key).copied().unwrap_or(0) + 1;
                gens.insert(key.clone(), next);
                next
            };
            // An empty filler filter saves as no filler at all, so
            // its preview is zero matches, not the whole catalog a
            // filter-less preview request returns.
            if key == FILLER_PREVIEW_KEY && filler_filter_is_empty(filter.as_deref()) {
                let snapshot = {
                    let mut live = previews_live.borrow_mut();
                    live.insert(key, FilterPreviewState::Count(0));
                    live.clone()
                };
                previews.set(snapshot);
                return;
            }
            {
                let mut live = previews_live.borrow_mut();
                live.insert(key.clone(), FilterPreviewState::Loading);
                previews.set(live.clone());
            }
            let services = services.clone();
            let previews = previews.clone();
            let previews_live = previews_live.clone();
            let preview_generations = preview_generations.clone();
            let preview_timers_inner = preview_timers.clone();
            let directories = directories.clone();
            let key_clone = key.clone();
            let timeout = Timeout::new(delay_ms, move || {
                preview_timers_inner.borrow_mut().remove(&key_clone);
                yew::platform::spawn_local(async move {
                    let result = services.tv_channels.preview_filter(filter, directories).await;
                    let latest = preview_generations.borrow().get(&key_clone).copied().unwrap_or(0);
                    if latest != gen {
                        return;
                    }
                    let value = match result {
                        Ok(Some(resp)) => FilterPreviewState::Count(resp.matched),
                        Ok(None) => FilterPreviewState::Count(0),
                        Err(crate::services::TvFilterPreviewError::InvalidFilter) => FilterPreviewState::Invalid,
                        Err(crate::services::TvFilterPreviewError::Unavailable) => FilterPreviewState::Unavailable,
                    };
                    let snapshot = {
                        let mut live = previews_live.borrow_mut();
                        live.insert(key_clone, value);
                        live.clone()
                    };
                    previews.set(snapshot);
                });
            });
            preview_timers.borrow_mut().insert(key, timeout);
        })
    };

    // Fetch live counts for every initial schedule item and filler on open.
    {
        let trigger = trigger_filter_preview.clone();
        let initial_rows = (*rows).clone();
        let initial_filler = initial_channel.filler.as_ref().and_then(|f| f.filter.clone());
        use_effect_with((), move |()| {
            for row in initial_rows {
                trigger.emit((row.id, row.item.collection.filter, 0));
            }
            trigger.emit((FILLER_PREVIEW_KEY.to_string(), initial_filler, 0));
            || {}
        });
    }

    let row_ids = Rc::new(rows.iter().map(|row| row.id.clone()).collect::<Vec<_>>());
    let on_reorder = {
        let rows = rows.clone();
        Callback::from(move |ordered_ids: Vec<String>| {
            if !draft_edit_allowed(saving) {
                return;
            }
            if let Some(reordered) = reorder_schedule_rows(&rows, &ordered_ids) {
                rows.set(reordered);
            }
        })
    };
    let reorder = use_pointer_reorder(row_ids, SCHEDULE_ROW_ATTR, None, on_reorder);

    let on_confirm = {
        let channel_draft = channel_draft.clone();
        let rows = rows.clone();
        let validation_error = validation_error.clone();
        let siblings = props.siblings.clone();
        let on_save = props.on_save.clone();
        let on_close = props.on_close.clone();
        let dialog_templates = dialog_templates.clone();
        let number_invalid = number_invalid.clone();
        Callback::from(move |result: DialogResult| {
            if result != DialogResult::Ok {
                on_close.emit(());
                return;
            }
            // A second confirm while saving, or a resend after
            // the save landed but its reload failed, must not
            // submit the draft again.
            if !draft_edit_allowed(saving) || reload_failed {
                return;
            }
            if *number_invalid {
                validation_error.set(Some("LABEL.TV_CHANNEL_VALIDATION_NUMBER_INVALID".to_string()));
                return;
            }
            let mut candidate = (*channel_draft).clone();
            candidate.schedule = rows.iter().map(|row| row.item.clone()).collect();
            if let Some(err_key) = validate_channel(&candidate, &siblings, dialog_templates.as_deref()) {
                validation_error.set(Some(err_key.to_string()));
                return;
            }
            validation_error.set(None);
            on_save.emit(normalize_channel(&candidate));
        })
    };

    let heading = if is_edit { translate.t(LABEL_EDIT_CHANNEL) } else { translate.t(LABEL_ADD_CHANNEL) };
    // Both actions stay disabled while a save or a reload retry
    // is pending: the disabled fieldset does not cover the
    // toolbar, and a cancel landing mid-save would hide the
    // dialog before the save outcome is known. They re-enable
    // when the save ends, including after a failure, so the
    // operator can retry.
    let actions = DialogActions {
        left: Some(vec![DialogAction::new(
            "close",
            "LABEL.CANCEL",
            DialogResult::Cancel,
            Some("Close".to_owned()),
            Some("secondary".to_string()),
        )
        .with_disabled(props.saving || props.reload_retrying)]),
        right: vec![DialogAction::new_focused(
            "save",
            "LABEL.SAVE",
            DialogResult::Ok,
            Some("Accept".to_owned()),
            Some("primary".to_string()),
        )
        .with_disabled(saving)],
    };

    let channel = (*channel_draft).clone();
    let profile = channel.profile.clone().unwrap_or_default();
    let filler = channel.filler.clone().unwrap_or_default();

    let idle_options = Rc::new(
        [TvIdle::OnDemand, TvIdle::KeepRunning]
            .into_iter()
            .map(|value| {
                DropDownOption::new(
                    &value.to_string(),
                    html! { { translate.t(idle_label_key(value)) } },
                    channel.idle == value,
                )
            })
            .collect::<Vec<_>>(),
    );

    let resolution_options = Rc::new(
        [TvResolution::H720, TvResolution::H1080]
            .into_iter()
            .map(|value| {
                DropDownOption::new(&value.to_string(), html! { { value.to_string() } }, profile.resolution == value)
            })
            .collect::<Vec<_>>(),
    );

    let hwaccel_options = Rc::new(
        [TvHwaccel::None, TvHwaccel::Vaapi, TvHwaccel::Qsv, TvHwaccel::Nvenc, TvHwaccel::Videotoolbox]
            .into_iter()
            .map(|value| {
                DropDownOption::new(
                    &value.to_string(),
                    html! { { translate.t(hwaccel_label_key(value)) } },
                    channel.hwaccel == value,
                )
            })
            .collect::<Vec<_>>(),
    );

    let slate_options = Rc::new(vec![DropDownOption::new(
        &TvSlate::ErrorSlate.to_string(),
        html! { { translate.t("LABEL.TV_CHANNEL_SLATE_ERROR") } },
        filler.slate == TvSlate::ErrorSlate,
    )]);

    let add_schedule_item = {
        let rows = rows.clone();
        let trigger = trigger_filter_preview.clone();
        Callback::from(move |_| {
            if !draft_edit_allowed(saving) {
                return;
            }
            let mut next = (*rows).clone();
            let id = next_schedule_row_id(&next);
            next.push(ScheduleRowDraft { id: id.clone(), item: default_schedule_item() });
            rows.set(next);
            trigger.emit((id, None, 0));
        })
    };

    let row_count = rows.len();
    let drag_hint = translate.t("LABEL.TV_CHANNEL_DRAG_REORDER");
    let up_hint = translate.t("LABEL.MOVE_UP");
    let down_hint = translate.t("LABEL.MOVE_DOWN");
    let delete_hint = translate.t("LABEL.DELETE");

    let schedule_rows_html = rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let row_id = row.id.clone();
            let item = row.item.clone();
            let is_moving = reorder.dragging.as_deref() == Some(row_id.as_str());
            let pointerdown = reorder.handle_pointerdown(row_id.clone());
            let keydown = reorder.handle_keydown(row_id.clone());

            let preview_badge = render_preview_badge(previews.get(&row_id), &translate);

            let on_filter_change = {
                let rows = rows.clone();
                let trigger = trigger_filter_preview.clone();
                let id = row_id.clone();
                Callback::from(move |value: Option<String>| {
                    if !draft_edit_allowed(saving) {
                        return;
                    }
                    let clean = get_trimmed_string(value.as_deref());
                    let mut next = (*rows).clone();
                    if let Some(entry) = next.iter_mut().find(|r| r.id == id) {
                        entry.item.collection.filter = value;
                    }
                    rows.set(next);
                    trigger.emit((id.clone(), clean, FILTER_PREVIEW_DEBOUNCE_MS));
                })
            };

            let order_options = Rc::new(
                [TvOrder::Chronological, TvOrder::SeasonEpisode, TvOrder::Shuffled, TvOrder::Random]
                    .into_iter()
                    .map(|value| {
                        DropDownOption::new(
                            &value.to_string(),
                            html! { { translate.t(order_label_key(value)) } },
                            item.order == value,
                        )
                    })
                    .collect::<Vec<_>>(),
            );
            let on_order_select = {
                let rows = rows.clone();
                let id = row_id.clone();
                Callback::from(move |(_, selection): (String, DropDownSelection)| {
                    if !draft_edit_allowed(saving) {
                        return;
                    }
                    if let DropDownSelection::Single(val) = selection {
                        if let Ok(parsed) = val.parse::<TvOrder>() {
                            let mut next = (*rows).clone();
                            if let Some(entry) = next.iter_mut().find(|r| r.id == id) {
                                entry.item.order = parsed;
                            }
                            rows.set(next);
                        }
                    }
                })
            };

            let mode_kind = ScheduleModeKind::from_mode(item.mode);
            let mode_options = Rc::new(
                [
                    ScheduleModeKind::One,
                    ScheduleModeKind::Multiple,
                    ScheduleModeKind::Duration,
                    ScheduleModeKind::Flood,
                ]
                .into_iter()
                .map(|kind| {
                    DropDownOption::new(kind.as_str(), html! { { translate.t(kind.label_key()) } }, kind == mode_kind)
                })
                .collect::<Vec<_>>(),
            );
            let on_mode_select = {
                let rows = rows.clone();
                let id = row_id.clone();
                Callback::from(move |(_, selection): (String, DropDownSelection)| {
                    if !draft_edit_allowed(saving) {
                        return;
                    }
                    if let DropDownSelection::Single(val) = selection {
                        let next_mode = match val.as_str() {
                            "multiple" => TvScheduleModeDto::Multiple { multiple: 2 },
                            "duration" => TvScheduleModeDto::Duration { duration: 60 },
                            "flood" => TvScheduleModeDto::Simple(TvScheduleModeSimple::Flood),
                            _ => TvScheduleModeDto::Simple(TvScheduleModeSimple::One),
                        };
                        let mut next = (*rows).clone();
                        if let Some(entry) = next.iter_mut().find(|r| r.id == id) {
                            entry.item.mode = next_mode;
                        }
                        rows.set(next);
                    }
                })
            };

            let on_mode_value_change = {
                let rows = rows.clone();
                let id = row_id.clone();
                Callback::from(move |val: Option<i64>| {
                    if !draft_edit_allowed(saving) {
                        return;
                    }
                    let numeric = u32_from_input(val);
                    let mut next = (*rows).clone();
                    if let Some(entry) = next.iter_mut().find(|r| r.id == id) {
                        entry.item.mode = match entry.item.mode {
                            TvScheduleModeDto::Multiple { .. } => TvScheduleModeDto::Multiple { multiple: numeric },
                            TvScheduleModeDto::Duration { .. } => TvScheduleModeDto::Duration { duration: numeric },
                            other => other,
                        };
                    }
                    rows.set(next);
                })
            };

            let start_kind = ScheduleStartKind::from_start(&item.start);
            let start_options = Rc::new(
                [ScheduleStartKind::Dynamic, ScheduleStartKind::Fixed]
                    .into_iter()
                    .map(|kind| {
                        DropDownOption::new(
                            kind.as_str(),
                            html! { { translate.t(kind.label_key()) } },
                            kind == start_kind,
                        )
                    })
                    .collect::<Vec<_>>(),
            );
            let on_start_select = {
                let rows = rows.clone();
                let id = row_id.clone();
                Callback::from(move |(_, selection): (String, DropDownSelection)| {
                    if !draft_edit_allowed(saving) {
                        return;
                    }
                    if let DropDownSelection::Single(val) = selection {
                        let next_start = match val.as_str() {
                            "fixed" => TvScheduleStartDto::Fixed { fixed: "20:00".to_string() },
                            _ => TvScheduleStartDto::Simple(TvScheduleStartSimple::Dynamic),
                        };
                        let mut next = (*rows).clone();
                        if let Some(entry) = next.iter_mut().find(|r| r.id == id) {
                            entry.item.start = next_start;
                        }
                        rows.set(next);
                    }
                })
            };
            let on_fixed_time_change = {
                let rows = rows.clone();
                let id = row_id.clone();
                Callback::from(move |val: String| {
                    if !draft_edit_allowed(saving) {
                        return;
                    }
                    let mut next = (*rows).clone();
                    if let Some(entry) = next.iter_mut().find(|r| r.id == id) {
                        entry.item.start = TvScheduleStartDto::Fixed { fixed: val };
                    }
                    rows.set(next);
                })
            };

            let move_up = {
                let rows = rows.clone();
                Callback::from(move |()| {
                    if !draft_edit_allowed(saving) {
                        return;
                    }
                    if let Some(target) = index.checked_sub(1) {
                        if let Some(next) = move_schedule_row(&rows, index, target) {
                            rows.set(next);
                        }
                    }
                })
            };
            let move_down = {
                let rows = rows.clone();
                Callback::from(move |()| {
                    if !draft_edit_allowed(saving) {
                        return;
                    }
                    if index + 1 < rows.len() {
                        if let Some(next) = move_schedule_row(&rows, index, index + 1) {
                            rows.set(next);
                        }
                    }
                })
            };
            let delete_row = {
                let rows = rows.clone();
                let id = row_id.clone();
                Callback::from(move |()| {
                    if !draft_edit_allowed(saving) {
                        return;
                    }
                    let mut next = (*rows).clone();
                    next.retain(|entry| entry.id != id);
                    rows.set(next);
                })
            };

            let mode_number_field = match item.mode {
                TvScheduleModeDto::Multiple { multiple } => html! {
                    <div class="tp__tv-schedule-row__sub">
                        <NumberInput
                            name={format!("mode_multiple_{row_id}")}
                            value={Some(i64::from(multiple))}
                            min_i64={Some(1)}
                            allow_empty_i64={true} allow_intermediate_i64={true}
                            on_change={on_mode_value_change}
                            placeholder={translate.t("LABEL.COUNT")}
                        />
                    </div>
                },
                TvScheduleModeDto::Duration { duration } => html! {
                    <div class="tp__tv-schedule-row__sub">
                        <NumberInput
                            name={format!("mode_duration_{row_id}")}
                            value={Some(i64::from(duration))}
                            min_i64={Some(1)}
                            allow_empty_i64={true} allow_intermediate_i64={true}
                            on_change={on_mode_value_change}
                            placeholder={translate.t("LABEL.TV_CHANNEL_MINUTES")}
                        />
                    </div>
                },
                _ => html! {},
            };

            let fixed_time_field = match &item.start {
                TvScheduleStartDto::Fixed { fixed } => html! {
                    <div class="tp__tv-schedule-row__sub">
                        <Input
                            name={format!("start_fixed_{row_id}")}
                            value={fixed.clone()}
                            placeholder={Some("HH:MM".to_string())}
                            on_change={Some(on_fixed_time_change)}
                        />
                    </div>
                },
                TvScheduleStartDto::Simple(_) => html! {},
            };

            // The filter field is a clickable div, not a native
            // control, so the disabled fieldset cannot freeze
            // it: while saving it renders as a read-only input
            // and its callback stays guarded.
            let filter_field = if saving {
                html! {
                    <Input
                        name={format!("filter_readonly_{row_id}")}
                        value={item.collection.filter.clone().unwrap_or_default()}
                        readonly={true}
                    />
                }
            } else {
                html! {
                    <FilterInput
                        filter={item.collection.filter.clone()}
                        on_change={on_filter_change}
                    />
                }
            };

            html! {
                <div
                    key={row_id.clone()}
                    data-tv-schedule-id={row_id.clone()}
                    class={classes!("tp__tv-schedule-row", is_moving.then_some("tp__tv-schedule-row--moving"))}
                >
                    <div class="tp__tv-schedule-row__bar">
                        <span
                            role="button"
                            tabindex={if saving { "-1" } else { "0" }}
                            aria-disabled={saving.to_string()}
                            class="tp__icon-button tp__tv-schedule-row__handle"
                            title={drag_hint.clone()}
                            aria-label={drag_hint.clone()}
                            onpointerdown={(!saving).then_some(pointerdown)}
                            onkeydown={(!saving).then_some(keydown)}
                        >
                            <AppIcon name="DragHandle" />
                        </span>
                        <span class="tp__tv-schedule-row__index">{ format!("#{}", index + 1) }</span>
                        { preview_badge }
                        <div class="tp__tv-schedule-row__actions">
                            <IconButton
                                name={format!("up_{row_id}")}
                                icon="ArrowUp"
                                hint={up_hint.clone()}
                                aria_disabled={Some(index == 0 || saving)}
                                class={if index == 0 || saving { "disabled" } else { "" }}
                                onclick={Callback::from(move |_| move_up.emit(()))}
                            />
                            <IconButton
                                name={format!("down_{row_id}")}
                                icon="ArrowDown"
                                hint={down_hint.clone()}
                                aria_disabled={Some(index + 1 >= row_count || saving)}
                                class={if index + 1 >= row_count || saving { "disabled" } else { "" }}
                                onclick={Callback::from(move |_| move_down.emit(()))}
                            />
                            <IconButton
                                name={format!("del_{row_id}")}
                                icon="Delete"
                                hint={delete_hint.clone()}
                                aria_disabled={Some(saving)}
                                class="tp__tv-schedule-row__delete"
                                onclick={Callback::from(move |_| delete_row.emit(()))}
                            />
                        </div>
                    </div>
                    <div class="tp__tv-schedule-row__grid">
                        <div class="tp__tv-schedule-row__filter">
                            { config_field_child!(translate.t("LABEL.FILTER"), "TV_CHANNEL.SCHEDULE_FILTER", { filter_field }) }
                        </div>
                        <div class="tp__tv-schedule-row__controls">
                            { config_field_child!(translate.t("LABEL.ORDER"), "TV_CHANNEL.SCHEDULE_ORDER", {
                                html! {
                                    <Select
                                        name={format!("order_{row_id}")} aria_label={Some(translate.t("LABEL.ORDER"))}
                                        options={order_options}
                                        readonly={saving}
                                        on_select={on_order_select}
                                    />
                                }
                            }) }
                            { config_field_child!(translate.t("LABEL.TV_CHANNEL_SCHEDULE_MODE"), "TV_CHANNEL.SCHEDULE_MODE", {
                                html! {
                                    <div class="tp__tv-schedule-row__compound">
                                        <Select
                                            name={format!("mode_{row_id}")} aria_label={Some(translate.t("LABEL.TV_CHANNEL_SCHEDULE_MODE"))}
                                            options={mode_options}
                                            readonly={saving}
                                            on_select={on_mode_select}
                                        />
                                        { mode_number_field }
                                    </div>
                                }
                            }) }
                            { config_field_child!(translate.t("LABEL.TV_CHANNEL_SCHEDULE_START"), "TV_CHANNEL.SCHEDULE_START", {
                                html! {
                                    <div class="tp__tv-schedule-row__compound">
                                        <Select
                                            name={format!("start_{row_id}")} aria_label={Some(translate.t("LABEL.TV_CHANNEL_SCHEDULE_START"))}
                                            options={start_options}
                                            readonly={saving}
                                            on_select={on_start_select}
                                        />
                                        { fixed_time_field }
                                    </div>
                                }
                            }) }
                        </div>
                    </div>
                </div>
            }
        })
        .collect::<Html>();

    let filler_preview_badge = render_preview_badge(previews.get(FILLER_PREVIEW_KEY), &translate);

    // The retry notice sits outside the fieldset: the fieldset takes
    // the draft lock, and a disabled fieldset would block the retry
    // that clears the pending reload.
    let content = html! {
        <>
            { if props.reload_failed {
                let retry = props.on_reload_retry.clone();
                html! {
                    <div class="tp__tv-channel-dialog__error" role="alert">
                        <span>{ translate.t("MESSAGES.TV_CHANNEL_SAVE_RELOAD_FAILED") }</span>
                        <TextButton
                            name="tv_channel_reload_retry"
                            icon="Refresh"
                            title={translate.t("LABEL.RETRY")}
                            disabled={props.reload_retrying}
                            onclick={Callback::from(move |_| retry.emit(()))}
                        />
                    </div>
                }
            } else {
                html! {}
            } }
            <fieldset class="tp__tv-channel-dialog" disabled={saving}>
            <h2>{ heading }</h2>
            <div class="tp__tv-channel-dialog__body">
                { if let Some(err_key) = (*validation_error).as_ref() {
                    html! { <div class="tp__tv-channel-dialog__error">{ translate.t(err_key) }</div> }
                } else {
                    html! {}
                } }
                <div class="tp__tv-channel-dialog__section">
                    <div class="tp__tv-channel-dialog__grid">
                        { config_field_child!(translate.t("LABEL.NAME"), "TV_CHANNEL.NAME", {
                            let channel_draft = channel_draft.clone();
                            html! {
                                <Input
                                    name="tv_channel_name"
                                    value={channel.name.to_string()}
                                    required={true}
                                    on_change={Some(Callback::from(move |value: String| {
                                        let mut next = (*channel_draft).clone();
                                        next.name = value.intern();
                                        channel_draft.set(next);
                                    }))}
                                />
                            }
                        }) }
                        { config_field_child!(translate.t("LABEL.NUMBER"), "TV_CHANNEL.NUMBER", {
                            let channel_draft = channel_draft.clone();
                            let number_invalid_change = number_invalid.clone();
                            let number_invalid_flag = number_invalid.clone();
                            html! {
                                <NumberInput
                                    name="tv_channel_number"
                                    u64_value={channel.number.map(u64::from)}
                                    allow_empty_u64={true}
                                    on_change_u64={Some(Callback::from(move |value: Option<u64>| {
                                        let (number, invalid) = channel_number_from_u64_input(value);
                                        number_invalid_change.set(invalid);
                                        if !invalid {
                                            let mut next = (*channel_draft).clone();
                                            next.number = number;
                                            channel_draft.set(next);
                                        }
                                    }))}
                                    on_invalid_u64={Some(Callback::from(move |_| {
                                        number_invalid_flag.set(true);
                                    }))}
                                />
                            }
                        }) }
                        { config_field_child!(translate.t("LABEL.LOGO"), "TV_CHANNEL.LOGO", {
                            let channel_draft = channel_draft.clone();
                            html! {
                                <Input
                                    name="tv_channel_logo"
                                    value={channel.logo.clone().unwrap_or_default()}
                                    on_change={Some(Callback::from(move |value: String| {
                                        let mut next = (*channel_draft).clone();
                                        next.logo = if value.trim().is_empty() { None } else { Some(value) };
                                        channel_draft.set(next);
                                    }))}
                                />
                            }
                        }) }
                        { config_field_child!(translate.t("LABEL.TV_CHANNEL_TIME_ZONE"), "TV_CHANNEL.TIME_ZONE", {
                            let channel_draft = channel_draft.clone();
                            html! {
                                <Input
                                    name="tv_channel_time_zone"
                                    value={channel.time_zone.clone().unwrap_or_default()}
                                    placeholder={Some("Europe/Berlin".to_string())}
                                    on_change={Some(Callback::from(move |value: String| {
                                        let mut next = (*channel_draft).clone();
                                        next.time_zone = if value.trim().is_empty() { None } else { Some(value) };
                                        channel_draft.set(next);
                                    }))}
                                />
                            }
                        }) }
                        { config_field_child!(translate.t("LABEL.TV_CHANNEL_IDLE_POLICY"), "TV_CHANNEL.IDLE", {
                            let channel_draft = channel_draft.clone();
                            html! {
                                <Select
                                    name="tv_channel_idle" aria_label={Some(translate.t("LABEL.TV_CHANNEL_IDLE_POLICY"))}
                                    options={idle_options}
                                    readonly={saving}
                                    on_select={Callback::from(move |(_, selection): (String, DropDownSelection)| {
                                        if !draft_edit_allowed(saving) {
                                            return;
                                        }
                                        if let DropDownSelection::Single(val) = selection {
                                            if let Ok(parsed) = val.parse::<TvIdle>() {
                                                let mut next = (*channel_draft).clone();
                                                next.idle = parsed;
                                                channel_draft.set(next);
                                            }
                                        }
                                    })}
                                />
                            }
                        }) }
                    </div>
                </div>

                <div class="tp__tv-channel-dialog__section">
                    <h3>{ translate.t("LABEL.TV_CHANNEL_PROFILE") }</h3>
                    <div class="tp__tv-channel-dialog__grid">
                        { config_field_child!(translate.t("LABEL.TV_CHANNEL_RESOLUTION"), "TV_CHANNEL.RESOLUTION", {
                            let channel_draft = channel_draft.clone();
                            html! {
                                <Select
                                    name="tv_channel_resolution" aria_label={Some(translate.t("LABEL.TV_CHANNEL_RESOLUTION"))}
                                    options={resolution_options}
                                    readonly={saving}
                                    on_select={Callback::from(move |(_, selection): (String, DropDownSelection)| {
                                        if !draft_edit_allowed(saving) {
                                            return;
                                        }
                                        if let DropDownSelection::Single(val) = selection {
                                            if let Ok(parsed) = val.parse::<TvResolution>() {
                                                let mut next = (*channel_draft).clone();
                                                let mut next_profile = next.profile.unwrap_or_default();
                                                next_profile.resolution = parsed;
                                                next.profile = Some(next_profile);
                                                channel_draft.set(next);
                                            }
                                        }
                                    })}
                                />
                            }
                        }) }
                        { config_field_child!(translate.t("LABEL.TV_CHANNEL_VIDEO_BITRATE"), "TV_CHANNEL.VIDEO_BITRATE", {
                            let channel_draft = channel_draft.clone();
                            html! {
                                <NumberInput
                                    name="tv_channel_video_bitrate"
                                    value={Some(i64::from(profile.video_bitrate_kbps))}
                                    min_i64={Some(1)}
                                    allow_empty_i64={true} allow_intermediate_i64={true}
                                    on_change={Callback::from(move |value: Option<i64>| {
                                        let kbps = u32_from_input(value);
                                        let mut next = (*channel_draft).clone();
                                        let mut next_profile = next.profile.unwrap_or_default();
                                        next_profile.video_bitrate_kbps = kbps;
                                        next.profile = Some(next_profile);
                                        channel_draft.set(next);
                                    })}
                                />
                            }
                        }) }
                        { config_field_child!(translate.t("LABEL.TV_CHANNEL_AUDIO_BITRATE"), "TV_CHANNEL.AUDIO_BITRATE", {
                            let channel_draft = channel_draft.clone();
                            html! {
                                <NumberInput
                                    name="tv_channel_audio_bitrate"
                                    value={Some(i64::from(profile.audio_bitrate_kbps))}
                                    min_i64={Some(1)}
                                    allow_empty_i64={true} allow_intermediate_i64={true}
                                    on_change={Callback::from(move |value: Option<i64>| {
                                        let kbps = u32_from_input(value);
                                        let mut next = (*channel_draft).clone();
                                        let mut next_profile = next.profile.unwrap_or_default();
                                        next_profile.audio_bitrate_kbps = kbps;
                                        next.profile = Some(next_profile);
                                        channel_draft.set(next);
                                    })}
                                />
                            }
                        }) }
                        { config_field_child!(translate.t("LABEL.TV_CHANNEL_HWACCEL"), "TV_CHANNEL.HWACCEL", {
                            let channel_draft = channel_draft.clone();
                            html! {
                                <Select
                                    name="tv_channel_hwaccel" aria_label={Some(translate.t("LABEL.TV_CHANNEL_HWACCEL"))}
                                    options={hwaccel_options}
                                    readonly={saving}
                                    on_select={Callback::from(move |(_, selection): (String, DropDownSelection)| {
                                        if !draft_edit_allowed(saving) {
                                            return;
                                        }
                                        if let DropDownSelection::Single(val) = selection {
                                            if let Ok(parsed) = val.parse::<TvHwaccel>() {
                                                let mut next = (*channel_draft).clone();
                                                next.hwaccel = parsed;
                                                channel_draft.set(next);
                                            }
                                        }
                                    })}
                                />
                            }
                        }) }
                    </div>
                </div>

                <div class="tp__tv-channel-dialog__section">
                    <div class="tp__tv-channel-dialog__section-head">
                        <h3>{ translate.t("LABEL.TV_CHANNEL_SCHEDULE") }</h3>
                        <TextButton
                            name="add_schedule_item"
                            icon="Add"
                            title={translate.t("LABEL.TV_CHANNEL_ADD_SCHEDULE_ITEM")}
                            class="primary"
                            disabled={saving}
                            onclick={add_schedule_item}
                        />
                    </div>
                    <div
                        ref={reorder.list_ref}
                        class={classes!(
                            "tp__tv-schedule-list",
                            reorder.dragging.is_some().then_some("tp__tv-schedule-list--dragging"),
                        )}
                        onpointermove={reorder.on_pointer_move}
                        onpointerup={reorder.on_pointer_up}
                        onpointercancel={reorder.on_pointer_cancel.clone()}
                        onlostpointercapture={reorder.on_pointer_cancel}
                    >
                        { schedule_rows_html }
                    </div>
                </div>

                <div class="tp__tv-channel-dialog__section">
                    <div class="tp__tv-channel-dialog__section-head">
                        <h3>{ translate.t("LABEL.TV_CHANNEL_FILLER") }</h3>
                        { filler_preview_badge }
                    </div>
                    <div class="tp__tv-channel-dialog__grid">
                        { config_field_child!(translate.t("LABEL.TV_CHANNEL_FILLER_FILTER"), "TV_CHANNEL.FILLER_FILTER", {
                            let channel_draft = channel_draft.clone();
                            let trigger = trigger_filter_preview.clone();
                            if saving {
                                html! {
                                    <Input
                                        name="tv_channel_filler_filter_readonly"
                                        value={filler.filter.clone().unwrap_or_default()}
                                        readonly={true}
                                    />
                                }
                            } else {
                            html! {
                                <FilterInput
                                    filter={filler.filter.clone()}
                                    on_change={Callback::from(move |value: Option<String>| {
                                        if !draft_edit_allowed(saving) {
                                            return;
                                        }
                                        let clean = get_trimmed_string(value.as_deref());
                                        let mut next = (*channel_draft).clone();
                                        let mut next_filler = next.filler.unwrap_or_default();
                                        next_filler.filter = value;
                                        next.filler = Some(next_filler);
                                        channel_draft.set(next);
                                        trigger.emit((FILLER_PREVIEW_KEY.to_string(), clean, FILTER_PREVIEW_DEBOUNCE_MS));
                                    })}
                                />
                            }
                            }
                        }) }
                        { config_field_child!(translate.t("LABEL.TV_CHANNEL_FILLER_SLATE"), "TV_CHANNEL.FILLER_SLATE", {
                            let channel_draft = channel_draft.clone();
                            html! {
                                <Select
                                    name="tv_channel_slate" aria_label={Some(translate.t("LABEL.TV_CHANNEL_FILLER_SLATE"))}
                                    options={slate_options}
                                    readonly={saving}
                                    on_select={Callback::from(move |(_, selection): (String, DropDownSelection)| {
                                        if !draft_edit_allowed(saving) {
                                            return;
                                        }
                                        if let DropDownSelection::Single(val) = selection {
                                            if let Ok(parsed) = val.parse::<TvSlate>() {
                                                let mut next = (*channel_draft).clone();
                                                let mut next_filler = next.filler.unwrap_or_default();
                                                next_filler.slate = parsed;
                                                next.filler = Some(next_filler);
                                                channel_draft.set(next);
                                            }
                                        }
                                    })}
                                />
                            }
                        }) }
                    </div>
                </div>
            </div>
            </fieldset>
        </>
    };

    html! {
        <ContentDialog
            content={content}
            actions={actions}
            close_on_backdrop_click={false}
            close_on_confirm={false}
            on_confirm={on_confirm}
        />
    }
}

fn filler_filter_is_empty(filter: Option<&str>) -> bool { filter.is_none_or(|filter| filter.trim().is_empty()) }

/// The badge label for a failed preview: an invalid expression
/// keeps the invalid label, a failed request is unavailable.
fn preview_error_label_key(state: &FilterPreviewState) -> Option<&'static str> {
    match state {
        FilterPreviewState::Invalid => Some("LABEL.TV_CHANNEL_FILTER_INVALID"),
        FilterPreviewState::Unavailable => Some("LABEL.TV_CHANNEL_FILTER_PREVIEW_UNAVAILABLE"),
        FilterPreviewState::Loading | FilterPreviewState::Count(_) => None,
    }
}

fn render_preview_badge(state: Option<&FilterPreviewState>, translate: &YewI18n) -> Html {
    match state {
        Some(FilterPreviewState::Loading) | None => {
            html! { <span class="tp__tv-filter-count tp__tv-filter-count--loading">{ "..." }</span> }
        }
        Some(FilterPreviewState::Count(count)) => {
            let label = translate.t("LABEL.TV_CHANNEL_FILTER_MATCHES").replace("{count}", &count.to_string());
            let class =
                if *count == 0 { "tp__tv-filter-count tp__tv-filter-count--empty" } else { "tp__tv-filter-count" };
            html! { <span class={class}>{ label }</span> }
        }
        Some(state @ (FilterPreviewState::Invalid | FilterPreviewState::Unavailable)) => {
            let key = preview_error_label_key(state).unwrap_or("LABEL.TV_CHANNEL_FILTER_PREVIEW_UNAVAILABLE");
            html! { <span class="tp__tv-filter-count tp__tv-filter-count--error">{ translate.t(key) }</span> }
        }
    }
}

fn order_label_key(order: TvOrder) -> &'static str {
    match order {
        TvOrder::Chronological => "LABEL.TV_CHANNEL_ORDER_CHRONOLOGICAL",
        TvOrder::SeasonEpisode => "LABEL.TV_CHANNEL_ORDER_SEASON_EPISODE",
        TvOrder::Shuffled => "LABEL.TV_CHANNEL_ORDER_SHUFFLED",
        TvOrder::Random => "LABEL.TV_CHANNEL_ORDER_RANDOM",
    }
}

pub(crate) fn idle_label_key(idle: TvIdle) -> &'static str {
    match idle {
        TvIdle::OnDemand => "LABEL.TV_CHANNEL_IDLE_ON_DEMAND",
        TvIdle::KeepRunning => "LABEL.TV_CHANNEL_IDLE_KEEP_RUNNING",
    }
}

fn hwaccel_label_key(hwaccel: TvHwaccel) -> &'static str {
    match hwaccel {
        TvHwaccel::None => "LABEL.TV_CHANNEL_HWACCEL_NONE",
        TvHwaccel::Vaapi => "LABEL.TV_CHANNEL_HWACCEL_VAAPI",
        TvHwaccel::Qsv => "LABEL.TV_CHANNEL_HWACCEL_QSV",
        TvHwaccel::Nvenc => "LABEL.TV_CHANNEL_HWACCEL_NVENC",
        TvHwaccel::Videotoolbox => "LABEL.TV_CHANNEL_HWACCEL_VIDEOTOOLBOX",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::TvCollectionDto;

    fn sample_channel(name: &str, number: Option<u32>) -> TvChannelDto {
        TvChannelDto {
            name: name.intern(),
            number,
            schedule: vec![TvScheduleItemDto {
                collection: TvCollectionDto { filter: Some("Group ~ \"Sci-Fi\"".to_string()), t_filter: None },
                ..TvScheduleItemDto::default()
            }],
            ..TvChannelDto::default()
        }
    }

    #[test]
    fn empty_filler_filters_preview_zero_matches_not_the_catalog() {
        assert!(filler_filter_is_empty(None));
        assert!(filler_filter_is_empty(Some("")));
        assert!(filler_filter_is_empty(Some("   ")));
        assert!(!filler_filter_is_empty(Some("Group ~ \"News\"")));
    }

    #[test]
    fn reorder_schedule_rows_preserves_stable_ids_and_rejects_mismatches() {
        let rows = rows_from_schedule(&[
            TvScheduleItemDto {
                collection: TvCollectionDto { filter: Some("Group ~ \"A\"".to_string()), t_filter: None },
                ..TvScheduleItemDto::default()
            },
            TvScheduleItemDto {
                collection: TvCollectionDto { filter: Some("Group ~ \"B\"".to_string()), t_filter: None },
                order: TvOrder::Shuffled,
                ..TvScheduleItemDto::default()
            },
        ]);
        assert_eq!(rows[0].id, "sched-1");
        assert_eq!(rows[1].id, "sched-2");

        let moved = move_schedule_row(&rows, 0, 1).expect("swap first and second");
        assert_eq!(moved[0].id, "sched-2");
        assert_eq!(moved[0].item.order, TvOrder::Shuffled);
        assert_eq!(moved[1].id, "sched-1");

        assert!(reorder_schedule_rows(&rows, &["sched-1".to_string()]).is_none());
        assert!(reorder_schedule_rows(&rows, &["sched-1".to_string(), "sched-1".to_string()]).is_none());
    }

    #[test]
    fn validate_channel_mirrors_backend_rules() {
        let siblings = vec![sample_channel("Movies", Some(10))];

        assert_eq!(
            validate_channel(&sample_channel("   ", Some(1)), &siblings, None),
            Some("LABEL.TV_CHANNEL_VALIDATION_NAME_REQUIRED")
        );
        assert_eq!(
            validate_channel(&sample_channel("Movies", Some(2)), &siblings, None),
            Some("LABEL.TV_CHANNEL_VALIDATION_NAME_DUPLICATE")
        );
        assert_eq!(
            validate_channel(&sample_channel("movies", Some(2)), &siblings, None),
            Some("LABEL.TV_CHANNEL_VALIDATION_NAME_DUPLICATE")
        );
        assert_eq!(
            validate_channel(&sample_channel("SciFi", Some(0)), &siblings, None),
            Some("LABEL.TV_CHANNEL_VALIDATION_NUMBER_MIN")
        );
        assert_eq!(
            validate_channel(&sample_channel("SciFi", Some(100_000)), &siblings, None),
            Some("LABEL.TV_CHANNEL_VALIDATION_NUMBER_MAX")
        );
        assert_eq!(validate_channel(&sample_channel("SciFi", Some(99_999)), &siblings, None), None);
        assert_eq!(
            validate_channel(&sample_channel("SciFi", Some(10)), &siblings, None),
            Some("LABEL.TV_CHANNEL_VALIDATION_NUMBER_DUPLICATE")
        );

        let mut bad_tz = sample_channel("SciFi", Some(11));
        bad_tz.time_zone = Some("Mars/Olympus".to_string());
        assert_eq!(validate_channel(&bad_tz, &siblings, None), Some("LABEL.TV_CHANNEL_VALIDATION_TIME_ZONE_INVALID"));

        let mut bad_fixed = sample_channel("SciFi", Some(11));
        bad_fixed.schedule[0].start = TvScheduleStartDto::Fixed { fixed: "25:00".to_string() };
        assert_eq!(
            validate_channel(&bad_fixed, &siblings, None),
            Some("LABEL.TV_CHANNEL_VALIDATION_FIXED_START_INVALID")
        );

        let mut bad_filter = sample_channel("SciFi", Some(11));
        bad_filter.schedule[0].collection.filter = Some("(((".to_string());
        assert_eq!(validate_channel(&bad_filter, &siblings, None), Some("LABEL.TV_CHANNEL_VALIDATION_FILTER_INVALID"));

        let mut empty_schedule = sample_channel("SciFi", Some(11));
        empty_schedule.schedule.clear();
        assert_eq!(
            validate_channel(&empty_schedule, &siblings, None),
            Some("LABEL.TV_CHANNEL_VALIDATION_SCHEDULE_REQUIRED")
        );

        let mut valid = sample_channel("SciFi", Some(11));
        valid.time_zone = Some("Europe/Berlin".to_string());
        valid.schedule[0].start = TvScheduleStartDto::Fixed { fixed: "20:00".to_string() };
        assert_eq!(validate_channel(&valid, &siblings, None), None);
    }

    #[test]
    fn normalize_channel_trims_strings_and_collapses_defaults() {
        let raw = TvChannelDto {
            name: "  Sci-Fi  ".intern(),
            number: Some(42),
            logo: Some("   ".to_string()),
            time_zone: Some(" UTC ".to_string()),
            schedule: vec![TvScheduleItemDto {
                collection: TvCollectionDto { filter: Some("  ".to_string()), t_filter: None },
                start: TvScheduleStartDto::Fixed { fixed: " 08:30 ".to_string() },
                ..TvScheduleItemDto::default()
            }],
            filler: Some(TvFillerDto { filter: Some(" ".to_string()), t_filter: None, slate: TvSlate::ErrorSlate }),
            idle: TvIdle::OnDemand,
            profile: Some(TvProfileDto::default()),
            hwaccel: TvHwaccel::Vaapi,
        };
        let normalized = normalize_channel(&raw);
        assert_eq!(normalized.name.as_ref(), "Sci-Fi");
        assert_eq!(normalized.logo, None);
        assert_eq!(normalized.time_zone.as_deref(), Some("UTC"));
        assert_eq!(normalized.schedule[0].collection.filter, None);
        assert_eq!(normalized.schedule[0].start, TvScheduleStartDto::Fixed { fixed: "08:30".to_string() });
        assert_eq!(normalized.filler, None);
        assert_eq!(normalized.profile, None);
        assert_eq!(normalized.hwaccel, TvHwaccel::Vaapi);
    }

    #[test]
    fn invalid_u32_input_stores_zero_so_validation_rejects_it() {
        assert_eq!(u32_from_input(Some(4000)), 4000);
        assert_eq!(u32_from_input(Some(0)), 0);
        assert_eq!(u32_from_input(None), 0);
        assert_eq!(u32_from_input(Some(-5)), 0);
        let mut channel = sample_channel("SciFi", Some(10));
        channel.schedule[0].mode = TvScheduleModeDto::Multiple { multiple: u32_from_input(None) };
        assert_eq!(validate_channel(&channel, &[], None), Some("LABEL.TV_CHANNEL_VALIDATION_MODE_COUNT_MIN"));
        let mut profiled = sample_channel("SciFi", Some(10));
        profiled.profile =
            Some(TvProfileDto { video_bitrate_kbps: u32_from_input(Some(0)), ..TvProfileDto::default() });
        assert_eq!(validate_channel(&profiled, &[], None), Some("LABEL.TV_CHANNEL_VALIDATION_BITRATE_MIN"));
    }

    #[test]
    fn channel_number_input_distinguishes_blank_from_invalid_text() {
        assert_eq!(channel_number_from_u64_input(None), (None, false), "blank clears the number");
        assert_eq!(channel_number_from_u64_input(Some(42)), (Some(42), false));
        assert_eq!(channel_number_from_u64_input(Some(0)), (Some(0), false));
        assert_eq!(
            channel_number_from_u64_input(Some(u64::from(u32::MAX) + 1)),
            (None, true),
            "overflow is invalid, not blank"
        );

        let mut channel = sample_channel("SciFi", channel_number_from_u64_input(Some(0)).0);
        assert_eq!(validate_channel(&channel, &[], None), Some("LABEL.TV_CHANNEL_VALIDATION_NUMBER_MIN"));
        channel.number = channel_number_from_u64_input(None).0;
        assert_eq!(validate_channel(&channel, &[], None), None, "blank stays a valid cleared number");
    }

    #[test]
    fn validate_channel_accepts_templated_filters_only_with_templates() {
        let mut templates = vec![PatternTemplate {
            name: "DRAMA".to_string(),
            value: shared::model::TemplateValue::Single(r#"Genre = "Drama""#.to_string()),
            placeholder: String::new(),
        }];
        let templates = shared::foundation::prepare_templates(&mut templates).expect("templates prepare");
        let mut channel = sample_channel("SciFi", Some(11));
        channel.schedule[0].collection.filter = Some("!DRAMA!".to_string());
        assert_eq!(
            validate_channel(&channel, &[], None),
            Some("LABEL.TV_CHANNEL_VALIDATION_FILTER_INVALID"),
            "a bare placeholder without templates stays invalid"
        );
        assert_eq!(validate_channel(&channel, &[], Some(&templates)), None);
    }

    #[test]
    fn saving_blocks_every_draft_edit() {
        assert!(draft_edit_allowed(false));
        assert!(!draft_edit_allowed(true), "filter, select, and drag edits must not land during a save");
    }

    #[test]
    fn draft_lock_covers_pending_reload_and_retry() {
        assert!(draft_edit_allowed(draft_locked(false, false, false)));
        assert!(!draft_edit_allowed(draft_locked(true, false, false)), "save in flight locks");
        assert!(!draft_edit_allowed(draft_locked(false, true, false)), "pending reload locks");
        assert!(!draft_edit_allowed(draft_locked(false, false, true)), "reload retry locks");
    }

    #[test]
    fn preview_error_labels_distinguish_invalid_from_unavailable() {
        assert_eq!(preview_error_label_key(&FilterPreviewState::Invalid), Some("LABEL.TV_CHANNEL_FILTER_INVALID"));
        assert_eq!(
            preview_error_label_key(&FilterPreviewState::Unavailable),
            Some("LABEL.TV_CHANNEL_FILTER_PREVIEW_UNAVAILABLE")
        );
        assert_eq!(preview_error_label_key(&FilterPreviewState::Count(3)), None);
        assert_eq!(preview_error_label_key(&FilterPreviewState::Loading), None);
    }
}
