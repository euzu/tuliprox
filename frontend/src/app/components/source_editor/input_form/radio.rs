use super::{common::CommonInputForm, ConfigInputFormAction, ConfigInputFormState};
use crate::{
    app::components::{
        build_options, input::Input, menu_item::MenuItem, number_input::NumberInput, popup_menu::PopupMenu,
        DropDownSelection, FilterInput, IconButton, Select, TableDefinition, TextButton,
    },
    config_field_child,
    i18n::use_translation,
    model::{DialogAction, DialogActions, DialogResult},
};
use shared::{
    model::{
        RadioFormat, RadioIdle, RadioInputConfigDto, RadioOrder, RadioStationDto, RADIO_BITRATE_MAX_KBPS,
        RADIO_BITRATE_MIN_KBPS, RADIO_MP3_BITRATES_KBPS,
    },
    utils::Internable,
};
use std::{rc::Rc, str::FromStr};
use strum::IntoEnumIterator;
use yew::prelude::*;

/// Trims a station like the backend prepare does: the name is
/// trimmed, and empty logo and filter text become unset.
pub fn normalize_station(station: &RadioStationDto) -> RadioStationDto {
    let trimmed = |value: &Option<String>| {
        value.as_ref().and_then(|text| {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_string())
        })
    };
    RadioStationDto {
        name: station.name.trim().intern(),
        logo: trimmed(&station.logo),
        filter: trimmed(&station.filter),
        t_filter: None,
        order: station.order,
        format: station.format,
        bitrate_kbps: station.bitrate_kbps,
        idle: station.idle,
    }
}

/// The draft bitrate for one number input event. Empty or
/// out-of-range text stores `0`, so submit validation rejects
/// it instead of silently keeping the previous value on screen.
fn bitrate_kbps_from_input(value: Option<i64>) -> Option<u16> { value.and_then(|value| u16::try_from(value).ok()) }

/// The apply error to show right now: a station-required error
/// clears as soon as the station list becomes valid, without
/// waiting for another Apply attempt.
pub fn visible_apply_error(apply_error: Option<&'static str>, stations: &[RadioStationDto]) -> Option<&'static str> {
    match apply_error {
        Some(key) if key == "MESSAGES.RADIO_STATION_REQUIRED" && radio_stations_apply_error(stations).is_none() => None,
        other => other,
    }
}

/// The apply-time error key for a station list, if it cannot save.
pub fn radio_stations_apply_error(stations: &[RadioStationDto]) -> Option<&'static str> {
    if stations.is_empty() {
        Some("MESSAGES.RADIO_STATION_REQUIRED")
    } else {
        None
    }
}

/// Client mirror of the backend station rules. Returns the i18n
/// key of the first violation, or none for a valid station.
pub fn validate_station(station: &RadioStationDto, others: &[RadioStationDto]) -> Option<&'static str> {
    let name = station.name.trim();
    if name.is_empty() {
        return Some("MESSAGES.RADIO_STATION_NAME_REQUIRED");
    }
    if others.iter().any(|other| other.name.trim().to_lowercase() == name.to_lowercase()) {
        return Some("MESSAGES.RADIO_STATION_NAME_DUPLICATE");
    }
    if !(RADIO_BITRATE_MIN_KBPS..=RADIO_BITRATE_MAX_KBPS).contains(&station.bitrate_kbps) {
        return Some("MESSAGES.RADIO_STATION_BITRATE_RANGE");
    }
    if station.format == RadioFormat::Mp3 && !RADIO_MP3_BITRATES_KBPS.contains(&station.bitrate_kbps) {
        return Some("MESSAGES.RADIO_STATION_BITRATE_MP3");
    }
    None
}

crate::app::components::define_table_columns! {
    enum StationColumn {
        Actions => ("actions", "TABLE_COLUMNS.ACTIONS") {
            can_hide: false,
            content: false,
        },
        Name => ("name", "LABEL.NAME"),
        Order => ("order", "LABEL.RADIO_ORDER"),
        Format => ("format", "LABEL.RADIO_FORMAT"),
        Bitrate => ("bitrate", "LABEL.RADIO_BITRATE"),
        Idle => ("idle", "LABEL.RADIO_IDLE"),
    }
}

const LABEL_RADIO_STATIONS: &str = "LABEL.RADIO_STATIONS";
const LABEL_ADD_STATION: &str = "LABEL.ADD_STATION";
const LABEL_EDIT_STATION: &str = "LABEL.EDIT_STATION";

#[derive(Properties, Clone)]
pub(super) struct RadioInputFormProps {
    pub state: UseReducerHandle<ConfigInputFormState>,
    pub allow_write: bool,
}

impl PartialEq for RadioInputFormProps {
    fn eq(&self, _other: &Self) -> bool { false }
}

fn stations_of(state: &ConfigInputFormState) -> Vec<RadioStationDto> {
    state.form.radio.as_ref().map_or_else(Vec::new, |radio| radio.stations.clone())
}

#[component]
pub(super) fn RadioInputForm(props: &RadioInputFormProps) -> Html {
    let translate = use_translation();
    let state = props.state.clone();
    let allow_write = props.allow_write;

    let popup_anchor_ref = use_state(|| None::<web_sys::Element>);
    let popup_is_open = use_state(|| false);
    let popup_index = use_state(|| None::<usize>);
    let dialog_open = use_state(|| false);
    let edit_index = use_state(|| None::<usize>);
    let draft = use_state(RadioStationDto::default);
    // The bitrate field keeps its cleared state instead of
    // bouncing back to 0; confirmation requires an in-range value.
    let bitrate_draft = use_state(|| None::<u16>);
    let draft_error = use_state(|| None::<&'static str>);

    let columns = use_memo(allow_write, |allow_write| {
        let mut columns = StationColumn::columns();
        if let Some(actions) = columns.first_mut() {
            actions.available = *allow_write;
        }
        columns
    });

    let open_dialog = {
        let dialog_open = dialog_open.clone();
        let edit_index = edit_index.clone();
        let draft = draft.clone();
        let bitrate_draft = bitrate_draft.clone();
        let draft_error = draft_error.clone();
        Callback::from(move |(index, station): (Option<usize>, RadioStationDto)| {
            edit_index.set(index);
            bitrate_draft.set(Some(station.bitrate_kbps));
            draft.set(station);
            draft_error.set(None);
            dialog_open.set(true);
        })
    };

    let handle_add = {
        let open_dialog = open_dialog.clone();
        Callback::from(move |_: String| open_dialog.emit((None, RadioStationDto::default())))
    };

    let handle_popup_open = {
        let popup_anchor_ref = popup_anchor_ref.clone();
        let popup_is_open = popup_is_open.clone();
        let popup_index = popup_index.clone();
        Callback::from(move |(index, event): (usize, MouseEvent)| {
            event.prevent_default();
            event.stop_propagation();
            if let Some(target) = event.target_dyn_into::<web_sys::Element>() {
                popup_anchor_ref.set(Some(target));
                popup_index.set(Some(index));
                popup_is_open.set(true);
            }
        })
    };

    let handle_popup_close = {
        let popup_is_open = popup_is_open.clone();
        Callback::from(move |()| popup_is_open.set(false))
    };

    let menu_click = {
        let popup_is_open = popup_is_open.clone();
        let popup_index = popup_index.clone();
        let open_dialog = open_dialog.clone();
        let state = state.clone();
        Callback::from(move |(name, _event): (String, MouseEvent)| {
            popup_is_open.set(false);
            let Some(index) = *popup_index else { return };
            let stations = stations_of(&state);
            let Some(station) = stations.get(index).cloned() else { return };
            match name.as_str() {
                "edit" => open_dialog.emit((Some(index), station)),
                "delete" => {
                    let mut stations = stations;
                    stations.remove(index);
                    state.dispatch(ConfigInputFormAction::Radio(Some(RadioInputConfigDto { stations })));
                }
                _ => {}
            }
        })
    };

    let dialog_result = {
        let dialog_open = dialog_open.clone();
        let edit_index = edit_index.clone();
        let draft = draft.clone();
        let bitrate_draft = bitrate_draft.clone();
        let draft_error = draft_error.clone();
        let state = state.clone();
        Callback::from(move |result: DialogResult| {
            if result != DialogResult::Ok {
                dialog_open.set(false);
                return;
            }
            let stations = stations_of(&state);
            let mut candidate = normalize_station(&draft);
            candidate.bitrate_kbps = (*bitrate_draft).unwrap_or(0);
            let others: Vec<RadioStationDto> = stations
                .iter()
                .enumerate()
                .filter(|(index, _)| Some(*index) != *edit_index)
                .map(|(_, station)| station.clone())
                .collect();
            if let Some(error_key) = validate_station(&candidate, &others) {
                draft_error.set(Some(error_key));
                return;
            }
            let mut stations = stations;
            match *edit_index {
                Some(index) if index < stations.len() => stations[index] = candidate,
                _ => stations.push(candidate),
            }
            state.dispatch(ConfigInputFormAction::Radio(Some(RadioInputConfigDto { stations })));
            dialog_open.set(false);
        })
    };

    let stations_hint = {
        let translate = translate.clone();
        let state = state.clone();
        match radio_stations_apply_error(&stations_of(&state)) {
            Some(key) => html! { <p class="tp__radio-station-dialog__error">{ translate.t(key) }</p> },
            None => html! {},
        }
    };

    let items: Rc<Vec<Rc<RadioStationDto>>> = Rc::new(stations_of(&state).into_iter().map(Rc::new).collect());

    let render_header_cell = {
        let translate = translate.clone();
        Callback::from(move |index: usize| match StationColumn::from_index(index) {
            Some(StationColumn::Actions) | None => html! {},
            Some(column) => html! { { translate.t(column.header_label()) } },
        })
    };

    let render_data_cell = {
        let translate = translate.clone();
        let handle_popup_open = handle_popup_open.clone();
        Callback::<(usize, usize, Rc<RadioStationDto>), Html>::from(
            move |(row, col, station): (usize, usize, Rc<RadioStationDto>)| match StationColumn::from_index(col) {
                Some(StationColumn::Actions) => {
                    let handle_popup_open = handle_popup_open.clone();
                    html! {
                        <IconButton name={row.to_string()} icon="Popup"
                            onclick={Callback::from(move |(name, event): (String, MouseEvent)| {
                                if let Ok(index) = name.parse::<usize>() {
                                    handle_popup_open.emit((index, event));
                                }
                            })} />
                    }
                }
                Some(StationColumn::Name) => html! { { station.name.as_ref() } },
                Some(StationColumn::Order) => html! { { translate.t(order_label_key(station.order)) } },
                Some(StationColumn::Format) => html! { { station.format.to_string() } },
                Some(StationColumn::Bitrate) => html! { { station.bitrate_kbps } },
                Some(StationColumn::Idle) => html! { { translate.t(idle_label_key(station.idle)) } },
                None => html! {},
            },
        )
    };

    let definition = Rc::new(TableDefinition::<RadioStationDto> {
        table_id: "radio_stations".into(),
        columns: Rc::new((*columns).clone()),
        row_key: Callback::from(|(_, station): (usize, Rc<RadioStationDto>)| station.name.as_ref().to_string().into()),
        items: Some(items),
        on_sort: Callback::noop(),
        render_header_cell,
        render_data_cell,
    });

    let table = html! {
        <div class="tp__form-list">
            { stations_hint }
            <crate::app::components::Table::<RadioStationDto> definition={definition} />
            <PopupMenu is_open={*popup_is_open} anchor_ref={(*popup_anchor_ref).clone()} on_close={handle_popup_close}>
                <MenuItem icon="Edit" name="edit" label={translate.t("LABEL.EDIT")} onclick={&menu_click}></MenuItem>
                <hr/>
                <MenuItem icon="Delete" name="delete" label={translate.t("LABEL.DELETE")} onclick={&menu_click} class="tp__delete_action"></MenuItem>
            </PopupMenu>
            if allow_write {
                <div class="tp__form-list__toolbar">
                    <TextButton
                        class="primary"
                        name="add_station"
                        icon="Add"
                        title={translate.t(LABEL_ADD_STATION)}
                        onclick={handle_add}
                    />
                </div>
            }
        </div>
    };

    let extra = config_field_child!(translate.t(LABEL_RADIO_STATIONS), "INPUT_FORM.RADIO_STATIONS", { table });

    let dialog = if *dialog_open {
        let heading =
            if edit_index.is_some() { translate.t(LABEL_EDIT_STATION) } else { translate.t(LABEL_ADD_STATION) };
        let actions = DialogActions {
            left: Some(vec![DialogAction::new(
                "close",
                "LABEL.CANCEL",
                DialogResult::Cancel,
                Some("Close".to_owned()),
                Some("secondary".to_string()),
            )]),
            right: vec![DialogAction::new(
                "submit",
                "LABEL.OK",
                DialogResult::Ok,
                Some("Accept".to_owned()),
                Some("primary".to_string()),
            )],
        };
        let content = html! {
            <div class="tp__radio-station-dialog">
                <h2>{ heading }</h2>
                { station_fields(&draft, &bitrate_draft, &draft_error, &translate) }
            </div>
        };
        html! {
            <crate::app::components::ContentDialog
                content={content}
                actions={actions}
                close_on_backdrop_click={false}
                close_on_confirm={false}
                on_confirm={dialog_result}
            />
        }
    } else {
        html! {}
    };

    html! {
        <div>
            <CommonInputForm state={state} allow_write={allow_write} show_url={false} extra={extra} />
            { dialog }
        </div>
    }
}

fn order_label_key(order: RadioOrder) -> &'static str {
    match order {
        RadioOrder::Sequential => "LABEL.RADIO_ORDER_SEQUENTIAL",
        RadioOrder::Shuffle => "LABEL.RADIO_ORDER_SHUFFLE",
        RadioOrder::Random => "LABEL.RADIO_ORDER_RANDOM",
    }
}

fn idle_label_key(idle: RadioIdle) -> &'static str {
    match idle {
        RadioIdle::OnDemand => "LABEL.RADIO_IDLE_ON_DEMAND",
        RadioIdle::PauseOnIdle => "LABEL.RADIO_IDLE_PAUSE_ON_IDLE",
        RadioIdle::KeepRunning => "LABEL.RADIO_IDLE_KEEP_RUNNING",
    }
}

fn set_draft<F: FnOnce(&mut RadioStationDto)>(draft: &UseStateHandle<RadioStationDto>, change: F) {
    let mut next = (**draft).clone();
    change(&mut next);
    draft.set(next);
}

fn station_fields(
    draft: &UseStateHandle<RadioStationDto>,
    bitrate_draft: &UseStateHandle<Option<u16>>,
    draft_error: &UseStateHandle<Option<&'static str>>,
    translate: &crate::i18n::YewI18n,
) -> Html {
    let station = (**draft).clone();

    let name_input = {
        let draft = draft.clone();
        config_field_child!(translate.t("LABEL.NAME"), "INPUT_FORM.RADIO_STATION_NAME", {
            html! {
                <Input name="station_name" value={station.name.as_ref().to_string()}
                    on_change={Some(Callback::from(move |value: String| {
                        set_draft(&draft, |next| next.name = value.intern());
                    }))} />
            }
        })
    };

    let logo_input = {
        let draft = draft.clone();
        config_field_child!(translate.t("LABEL.RADIO_LOGO"), "INPUT_FORM.RADIO_STATION_LOGO", {
            html! {
                <Input name="station_logo" value={station.logo.clone().unwrap_or_default()}
                    on_change={Some(Callback::from(move |value: String| {
                        set_draft(&draft, |next| next.logo = (!value.trim().is_empty()).then_some(value));
                    }))} />
            }
        })
    };

    let filter_input = {
        let draft = draft.clone();
        config_field_child!(translate.t("LABEL.FILTER"), "INPUT_FORM.RADIO_STATION_FILTER", {
            html! {
                <FilterInput filter={station.filter.clone()}
                    on_change={Callback::from(move |value: Option<String>| {
                        set_draft(&draft, |next| next.filter = value);
                    })} />
            }
        })
    };

    let order_select = {
        let draft = draft.clone();
        let options = Rc::new(build_options(RadioOrder::iter(), &station.order, |value| {
            html! { translate.t(order_label_key(*value)) }
        }));
        config_field_child!(translate.t("LABEL.RADIO_ORDER"), "INPUT_FORM.RADIO_STATION_ORDER", {
            html! {
                <Select name="station_order" aria_label={Some(translate.t("LABEL.RADIO_ORDER"))} {options}
                    on_select={Callback::from(move |(_name, selection): (String, DropDownSelection)| {
                        if let DropDownSelection::Single(value) = selection {
                            if let Ok(order) = RadioOrder::from_str(&value) {
                                let mut next = (*draft).clone();
                                next.order = order;
                                draft.set(next);
                            }
                        }
                    })} />
            }
        })
    };

    let format_select = {
        let draft = draft.clone();
        let options = Rc::new(build_options(RadioFormat::iter(), &station.format, |value| {
            html! { value.to_string() }
        }));
        config_field_child!(translate.t("LABEL.RADIO_FORMAT"), "INPUT_FORM.RADIO_STATION_FORMAT", {
            html! {
                <Select name="station_format" aria_label={Some(translate.t("LABEL.RADIO_FORMAT"))} {options}
                    on_select={Callback::from(move |(_name, selection): (String, DropDownSelection)| {
                        if let DropDownSelection::Single(value) = selection {
                            if let Ok(format) = RadioFormat::from_str(&value) {
                                let mut next = (*draft).clone();
                                next.format = format;
                                draft.set(next);
                            }
                        }
                    })} />
            }
        })
    };

    let bitrate_input = {
        let bitrate_draft = bitrate_draft.clone();
        config_field_child!(translate.t("LABEL.RADIO_BITRATE"), "INPUT_FORM.RADIO_STATION_BITRATE", {
            html! {
                <NumberInput name="station_bitrate" value={(*bitrate_draft).map(i64::from)}
                    min_i64={Some(i64::from(RADIO_BITRATE_MIN_KBPS))}
                    max_i64={Some(i64::from(RADIO_BITRATE_MAX_KBPS))}
                    allow_empty_i64={true} allow_intermediate_i64={true}
                    on_change={Callback::from(move |value: Option<i64>| {
                        bitrate_draft.set(bitrate_kbps_from_input(value));
                    })} />
            }
        })
    };

    let idle_select = {
        let draft = draft.clone();
        let options = Rc::new(build_options(RadioIdle::iter(), &station.idle, |value| {
            html! { translate.t(idle_label_key(*value)) }
        }));
        config_field_child!(translate.t("LABEL.RADIO_IDLE"), "INPUT_FORM.RADIO_STATION_IDLE", {
            html! {
                <Select name="station_idle" aria_label={Some(translate.t("LABEL.RADIO_IDLE"))} {options}
                    on_select={Callback::from(move |(_name, selection): (String, DropDownSelection)| {
                        if let DropDownSelection::Single(value) = selection {
                            if let Ok(idle) = RadioIdle::from_str(&value) {
                                let mut next = (*draft).clone();
                                next.idle = idle;
                                draft.set(next);
                            }
                        }
                    })} />
            }
        })
    };

    let error = match **draft_error {
        Some(key) => html! { <p class="tp__radio-station-dialog__error">{ translate.t(key) }</p> },
        None => html! {},
    };

    html! {
        <div class="tp__radio-station-dialog__fields">
            { name_input }
            { logo_input }
            { filter_input }
            { order_select }
            { format_select }
            { bitrate_input }
            { idle_select }
            { error }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn station(name: &str, bitrate: u16) -> RadioStationDto {
        RadioStationDto { name: name.intern(), bitrate_kbps: bitrate, ..RadioStationDto::default() }
    }

    #[test]
    fn validation_mirrors_the_backend_name_and_bitrate_rules() {
        let others = [station("Jazz", 192)];
        assert_eq!(validate_station(&station("", 192), &others), Some("MESSAGES.RADIO_STATION_NAME_REQUIRED"));
        assert_eq!(validate_station(&station("   ", 192), &others), Some("MESSAGES.RADIO_STATION_NAME_REQUIRED"));
        assert_eq!(validate_station(&station("Jazz", 192), &others), Some("MESSAGES.RADIO_STATION_NAME_DUPLICATE"));
        assert_eq!(validate_station(&station(" Jazz ", 192), &others), Some("MESSAGES.RADIO_STATION_NAME_DUPLICATE"));
        assert_eq!(validate_station(&station("jazz", 192), &others), Some("MESSAGES.RADIO_STATION_NAME_DUPLICATE"));
        assert_eq!(validate_station(&station("Rock", 63), &others), Some("MESSAGES.RADIO_STATION_BITRATE_RANGE"));
        assert_eq!(validate_station(&station("Rock", 321), &others), Some("MESSAGES.RADIO_STATION_BITRATE_RANGE"));
        assert_eq!(validate_station(&station("Rock", 64), &others), None);
        assert_eq!(validate_station(&station("Rock", 320), &others), None);
        assert_eq!(
            validate_station(&station("Rock", 65), &others),
            Some("MESSAGES.RADIO_STATION_BITRATE_MP3"),
            "an MP3 rate outside the Layer III table encodes at a different rate"
        );
        let mut aac_station = station("Rock", 65);
        aac_station.format = RadioFormat::Aac;
        assert_eq!(validate_station(&aac_station, &others), None, "AAC accepts every rate in the range");
    }

    #[test]
    fn cleared_bitrate_stays_empty_until_confirmed() {
        assert_eq!(bitrate_kbps_from_input(None), None);
        assert_eq!(bitrate_kbps_from_input(Some(192)), Some(192));
        assert_eq!(bitrate_kbps_from_input(Some(-5)), None);
        assert_eq!(radio_stations_apply_error(&[]), Some("MESSAGES.RADIO_STATION_REQUIRED"));
        assert_eq!(radio_stations_apply_error(&[station("Jazz", 192)]), None);
        assert_eq!(
            visible_apply_error(Some("MESSAGES.RADIO_STATION_REQUIRED"), &[station("Jazz", 192)]),
            None,
            "adding a valid station clears the toolbar error at once"
        );
        assert_eq!(
            visible_apply_error(Some("MESSAGES.RADIO_STATION_REQUIRED"), &[]),
            Some("MESSAGES.RADIO_STATION_REQUIRED")
        );
        assert_eq!(
            visible_apply_error(Some("error.other"), &[station("Jazz", 192)]),
            Some("error.other"),
            "unrelated errors are untouched"
        );
    }

    #[test]
    fn normalization_trims_text_and_clears_empty_optionals() {
        let mut station = station("  Jazz  ", 128);
        station.logo = Some("  https://example.invalid/logo.png  ".to_string());
        station.filter = Some("   ".to_string());
        let normalized = normalize_station(&station);
        assert_eq!(normalized.name.as_ref(), "Jazz");
        assert_eq!(normalized.logo.as_deref(), Some("https://example.invalid/logo.png"));
        assert_eq!(normalized.filter, None);
        assert_eq!(normalized.bitrate_kbps, 128);
    }

    #[test]
    fn editing_the_same_station_never_conflicts_with_itself() {
        let stations = [station("Jazz", 192), station("Rock", 192)];
        let others: Vec<RadioStationDto> =
            stations.iter().enumerate().filter(|(index, _)| *index != 0).map(|(_, s)| s.clone()).collect();
        assert_eq!(validate_station(&stations[0], &others), None);
        assert_eq!(validate_station(&station("Rock", 192), &others), Some("MESSAGES.RADIO_STATION_NAME_DUPLICATE"));
    }

    #[test]
    fn invalid_bitrate_input_stays_empty_so_validation_rejects_it() {
        assert_eq!(bitrate_kbps_from_input(Some(192)), Some(192));
        assert_eq!(bitrate_kbps_from_input(None), None);
        assert_eq!(bitrate_kbps_from_input(Some(-5)), None);
        assert_eq!(bitrate_kbps_from_input(Some(99999)), None);
        assert_eq!(
            validate_station(&station("Rock", bitrate_kbps_from_input(None).unwrap_or(0)), &[]),
            Some("MESSAGES.RADIO_STATION_BITRATE_RANGE")
        );
    }
}
