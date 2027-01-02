//! Ordered strategy list editor for a generated EPG source.

use super::list_ops::{delete_at, move_down, move_up};
use crate::{
    app::components::{
        define_table_columns, input::Input, make_translated_header_callback, selection_first, ContentDialog,
        DropDownOption, DropDownSelection, IconButton, KeyValueEditor, Select, Table, TableDefinition, TextButton,
    },
    config_field_child, edit_field_number_u16, edit_field_number_u8, edit_field_text, edit_field_text_option,
    generate_form_reducer,
    i18n::use_translation,
    model::{DialogAction, DialogActions, DialogResult},
    use_default_form_reducer,
};
use regex::Regex;
use shared::model::{
    ChannelNameStrategyDto, EpgNameFieldDto, EpgStrategyDto, GapFillStrategyDto, NamePatternStrategyDto,
};
use std::{
    collections::{BTreeMap, HashMap},
    rc::Rc,
};
use web_sys::window;
use yew::{create_portal, prelude::*};

const STRATEGY_CHANNEL_NAME: &str = "channel_name";
const STRATEGY_NAME_PATTERN: &str = "name_pattern";
const STRATEGY_GAP_FILL: &str = "gap_fill";

const FIELD_CAPTION: &str = "caption";
const FIELD_NAME: &str = "name";
const FIELD_TITLE: &str = "title";

define_table_columns! {
    enum StrategyColumn {
        Actions => ("actions", "TABLE_COLUMNS.ACTIONS") {
            can_hide: false,
            content: false,
            header_label: Some("LABEL.EMPTY"),
        },
        Type => ("type", "LABEL.TYPE") { can_hide: false },
        Details => ("details", "LABEL.EPG_STRATEGY_DETAILS") { can_hide: false },
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum StrategyKind {
    ChannelName,
    NamePattern,
    GapFill,
}

impl StrategyKind {
    const ALL: [Self; 3] = [Self::ChannelName, Self::NamePattern, Self::GapFill];

    const fn of(strategy: &EpgStrategyDto) -> Self {
        match strategy {
            EpgStrategyDto::ChannelName(_) => Self::ChannelName,
            EpgStrategyDto::NamePattern(_) => Self::NamePattern,
            EpgStrategyDto::GapFill(_) => Self::GapFill,
        }
    }

    const fn key(self) -> &'static str {
        match self {
            Self::ChannelName => STRATEGY_CHANNEL_NAME,
            Self::NamePattern => STRATEGY_NAME_PATTERN,
            Self::GapFill => STRATEGY_GAP_FILL,
        }
    }

    const fn label_key(self) -> &'static str {
        match self {
            Self::ChannelName => "LABEL.EPG_STRATEGY_CHANNEL_NAME",
            Self::NamePattern => "LABEL.EPG_STRATEGY_NAME_PATTERN",
            Self::GapFill => "LABEL.EPG_STRATEGY_GAP_FILL",
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        match key {
            STRATEGY_CHANNEL_NAME => Some(Self::ChannelName),
            STRATEGY_NAME_PATTERN => Some(Self::NamePattern),
            STRATEGY_GAP_FILL => Some(Self::GapFill),
            _ => None,
        }
    }
}

const NAME_FIELDS: [(EpgNameFieldDto, &str, &str); 3] = [
    (EpgNameFieldDto::Caption, FIELD_CAPTION, "LABEL.CAPTION"),
    (EpgNameFieldDto::Name, FIELD_NAME, "LABEL.NAME"),
    (EpgNameFieldDto::Title, FIELD_TITLE, "LABEL.TITLE"),
];

fn name_field_from_key(key: &str) -> Option<EpgNameFieldDto> {
    NAME_FIELDS.iter().find(|(_, id, _)| *id == key).map(|(field, _, _)| *field)
}

generate_form_reducer!(
    state: ChannelNameStrategyFormState { form: ChannelNameStrategyDto },
    action_name: ChannelNameStrategyFormAction,
    fields {
        Field => field: EpgNameFieldDto,
        Pattern => pattern: Option<String>,
        Title => title: Option<String>,
        Description => description: Option<String>,
        BlockHours => block_hours: u8,
    }
);

generate_form_reducer!(
    state: NamePatternStrategyFormState { form: NamePatternStrategyDto },
    action_name: NamePatternStrategyFormAction,
    fields {
        Field => field: EpgNameFieldDto,
        Pattern => pattern: String,
        TimeFormat => time_format: String,
        DateFormat => date_format: Option<String>,
        Timezone => timezone: Option<String>,
        TzAliases => tz_aliases: BTreeMap<String, String>,
        DurationMinutes => duration_minutes: u16,
        Title => title: Option<String>,
        Description => description: Option<String>,
        UpcomingTitle => upcoming_title: Option<String>,
        EndedTitle => ended_title: Option<String>,
        FillerBlockHours => filler_block_hours: u8,
    }
);

generate_form_reducer!(
    state: GapFillStrategyFormState { form: GapFillStrategyDto },
    action_name: GapFillStrategyFormAction,
    fields {
        Title => title: String,
        Description => description: String,
        BlockHours => block_hours: u8,
        MinGapMinutes => min_gap_minutes: u16,
    }
);

/// Checks regex syntax locally so obvious pattern typos are flagged before save;
/// full placeholder, format, and group validation runs on the backend.
pub fn strategy_pattern_error(
    kind: StrategyKind,
    channel_pattern: Option<&str>,
    event_pattern: &str,
) -> Option<&'static str> {
    match kind {
        StrategyKind::ChannelName => {
            let pattern = channel_pattern.map(str::trim).filter(|value| !value.is_empty());
            pattern.and_then(|value| Regex::new(value).err().map(|_| "MESSAGES.EPG_SOURCE_PATTERN_INVALID"))
        }
        StrategyKind::NamePattern => {
            let pattern = event_pattern.trim();
            if pattern.is_empty() || Regex::new(pattern).is_err() {
                Some("MESSAGES.EPG_SOURCE_PATTERN_INVALID")
            } else {
                None
            }
        }
        StrategyKind::GapFill => None,
    }
}

pub fn upsert_strategy(entries: &mut Vec<EpgStrategyDto>, editing: Option<usize>, entry: EpgStrategyDto) {
    match editing {
        Some(index) => {
            if let Some(current) = entries.get_mut(index) {
                *current = entry;
            }
        }
        None => entries.push(entry),
    }
}

pub fn strategy_summary(strategy: &EpgStrategyDto) -> String {
    match strategy {
        EpgStrategyDto::ChannelName(cfg) => {
            let head = cfg.pattern.as_deref().or(cfg.title.as_deref()).unwrap_or("{name}");
            format!("{head} ({}h)", cfg.block_hours)
        }
        EpgStrategyDto::NamePattern(cfg) => {
            format!("{} ({}m)", cfg.pattern, cfg.duration_minutes)
        }
        EpgStrategyDto::GapFill(cfg) => {
            format!("{} ({}h)", cfg.title, cfg.block_hours)
        }
    }
}

#[derive(Properties, Clone, PartialEq)]
pub struct EpgStrategyEditorProps {
    pub strategies: Rc<Vec<EpgStrategyDto>>,
    #[prop_or_else(Callback::noop)]
    pub on_change: Callback<Vec<EpgStrategyDto>>,
    #[prop_or(true)]
    pub readonly: bool,
}

#[component]
pub fn EpgStrategyEditor(props: &EpgStrategyEditorProps) -> Html {
    let translate = use_translation();
    let strategies = Rc::clone(&props.strategies);
    let on_change = props.on_change.clone();
    let readonly = props.readonly;

    let dialog_open = use_state(|| false);
    let editing = use_state(|| None::<usize>);
    let draft_type = use_state(|| StrategyKind::ChannelName);
    let channel_name_state =
        use_default_form_reducer!(ChannelNameStrategyFormState { form: ChannelNameStrategyDto::default() });
    let name_pattern_state =
        use_default_form_reducer!(NamePatternStrategyFormState { form: NamePatternStrategyDto::default() });
    let gap_fill_state = use_default_form_reducer!(GapFillStrategyFormState { form: GapFillStrategyDto::default() });

    let open_add = {
        let dialog_open = dialog_open.clone();
        let editing = editing.clone();
        let draft_type = draft_type.clone();
        let channel_name_state = channel_name_state.clone();
        let name_pattern_state = name_pattern_state.clone();
        let gap_fill_state = gap_fill_state.clone();
        Callback::from(move |_: String| {
            editing.set(None);
            draft_type.set(StrategyKind::ChannelName);
            channel_name_state.dispatch(ChannelNameStrategyFormAction::SetAll(ChannelNameStrategyDto::default()));
            name_pattern_state.dispatch(NamePatternStrategyFormAction::SetAll(NamePatternStrategyDto::default()));
            gap_fill_state.dispatch(GapFillStrategyFormAction::SetAll(GapFillStrategyDto::default()));
            dialog_open.set(true);
        })
    };

    let open_edit = {
        let dialog_open = dialog_open.clone();
        let editing = editing.clone();
        let draft_type = draft_type.clone();
        let channel_name_state = channel_name_state.clone();
        let name_pattern_state = name_pattern_state.clone();
        let gap_fill_state = gap_fill_state.clone();
        let strategies = Rc::clone(&strategies);
        Callback::from(move |index: usize| {
            let Some(strategy) = strategies.get(index) else { return };
            editing.set(Some(index));
            draft_type.set(StrategyKind::of(strategy));
            channel_name_state.dispatch(ChannelNameStrategyFormAction::SetAll(ChannelNameStrategyDto::default()));
            name_pattern_state.dispatch(NamePatternStrategyFormAction::SetAll(NamePatternStrategyDto::default()));
            gap_fill_state.dispatch(GapFillStrategyFormAction::SetAll(GapFillStrategyDto::default()));
            match strategy {
                EpgStrategyDto::ChannelName(cfg) => {
                    channel_name_state.dispatch(ChannelNameStrategyFormAction::SetAll(cfg.clone()));
                }
                EpgStrategyDto::NamePattern(cfg) => {
                    name_pattern_state.dispatch(NamePatternStrategyFormAction::SetAll((**cfg).clone()));
                }
                EpgStrategyDto::GapFill(cfg) => {
                    gap_fill_state.dispatch(GapFillStrategyFormAction::SetAll(cfg.clone()));
                }
            }
            dialog_open.set(true);
        })
    };

    let pattern_error_key = strategy_pattern_error(
        *draft_type,
        channel_name_state.form.pattern.as_deref(),
        &name_pattern_state.form.pattern,
    );
    let pattern_error_text = pattern_error_key.map(|key| translate.t(key));

    let handle_dialog_result = {
        let dialog_open = dialog_open.clone();
        let editing = editing.clone();
        let draft_type = draft_type.clone();
        let channel_name_state = channel_name_state.clone();
        let name_pattern_state = name_pattern_state.clone();
        let gap_fill_state = gap_fill_state.clone();
        let strategies = Rc::clone(&strategies);
        let on_change = on_change.clone();
        Callback::from(move |result: DialogResult| {
            if result != DialogResult::Ok {
                dialog_open.set(false);
                return;
            }
            if strategy_pattern_error(
                *draft_type,
                channel_name_state.form.pattern.as_deref(),
                &name_pattern_state.form.pattern,
            )
            .is_some()
            {
                return;
            }
            let strategy = match *draft_type {
                StrategyKind::ChannelName => EpgStrategyDto::ChannelName(channel_name_state.form.clone()),
                StrategyKind::NamePattern => EpgStrategyDto::NamePattern(Box::new(name_pattern_state.form.clone())),
                StrategyKind::GapFill => EpgStrategyDto::GapFill(gap_fill_state.form.clone()),
            };
            let mut updated = (*strategies).clone();
            upsert_strategy(&mut updated, *editing, strategy);
            on_change.emit(updated);
            dialog_open.set(false);
        })
    };

    let on_type_select = {
        let draft_type = draft_type.clone();
        Callback::from(move |(_name, selection): (String, DropDownSelection)| {
            if let Some(kind) = selection_first(&selection).and_then(StrategyKind::from_key) {
                draft_type.set(kind);
            }
        })
    };

    let render_field_select =
        |name: &'static str, current: EpgNameFieldDto, on_select: Callback<(String, DropDownSelection)>| {
            let options = Rc::new(
                NAME_FIELDS
                    .iter()
                    .map(|(field, id, label)| DropDownOption::new(id, html! { translate.t(label) }, *field == current))
                    .collect::<Vec<_>>(),
            );
            config_field_child!(translate.t("LABEL.MATCH_FIELD"), "NAMED_EPG_SOURCE.MATCH_FIELD", {
                html! {
                    <Select
                        name={name}
                        aria_label={Some(translate.t("LABEL.MATCH_FIELD"))}
                        multi_select={false}
                        options={options}
                        on_select={on_select}
                    />
                }
            })
        };

    let render_data_cell = {
        let translator = translate.clone();
        let on_change = on_change.clone();
        let strategies = Rc::clone(&strategies);
        let open_edit = open_edit.clone();
        let count = strategies.len();
        Callback::<(usize, usize, Rc<EpgStrategyDto>), Html>::from(
            move |(row, col, item): (usize, usize, Rc<EpgStrategyDto>)| match StrategyColumn::from_index(col) {
                Some(StrategyColumn::Actions) => {
                    if readonly {
                        html! {}
                    } else {
                        let make_cb = |op: fn(&mut Vec<EpgStrategyDto>, usize)| {
                            let strategies = Rc::clone(&strategies);
                            let on_change = on_change.clone();
                            Callback::from(move |(_name, _event): (String, MouseEvent)| {
                                let mut updated = (*strategies).clone();
                                op(&mut updated, row);
                                on_change.emit(updated);
                            })
                        };
                        let edit_cb = {
                            let open_edit = open_edit.clone();
                            Callback::from(move |(_name, _event): (String, MouseEvent)| open_edit.emit(row))
                        };
                        html! {
                            <div class="tp__epg-strategy-editor__actions">
                                <IconButton name={format!("edit-strategy-{row}")} icon="Edit"
                                    hint={translator.t("LABEL.EDIT")} onclick={edit_cb} />
                                <IconButton name={format!("move-up-strategy-{row}")} icon="ArrowUp"
                                    hint={translator.t("LABEL.MOVE_UP")} aria_disabled={row == 0}
                                    onclick={make_cb(|items, index| move_up(items, index))} />
                                <IconButton name={format!("move-down-strategy-{row}")} icon="ArrowDown"
                                    hint={translator.t("LABEL.MOVE_DOWN")} aria_disabled={row + 1 >= count}
                                    onclick={make_cb(|items, index| move_down(items, index))} />
                                <IconButton name={format!("delete-strategy-{row}")} icon="Delete"
                                    hint={translator.t("LABEL.DELETE")} onclick={make_cb(delete_at)} />
                            </div>
                        }
                    }
                }
                Some(StrategyColumn::Type) => html! { translator.t(StrategyKind::of(&item).label_key()) },
                Some(StrategyColumn::Details) => html! { strategy_summary(&item) },
                None => html! {},
            },
        )
    };

    let table_definition = {
        let items = if strategies.is_empty() {
            None
        } else {
            Some(Rc::new(strategies.iter().cloned().map(Rc::new).collect::<Vec<_>>()))
        };
        Rc::new(TableDefinition::<EpgStrategyDto> {
            table_id: "epg_source.strategies".into(),
            columns: Rc::new(StrategyColumn::columns()),
            row_key: Callback::from(|(index, _item): (usize, Rc<EpgStrategyDto>)| index.to_string().into()),
            items,
            on_sort: Callback::noop(),
            render_header_cell: make_translated_header_callback(translate.clone(), |index| {
                StrategyColumn::from_index(index).map(StrategyColumn::header_label)
            }),
            render_data_cell,
        })
    };

    let type_options = Rc::new(
        StrategyKind::ALL
            .iter()
            .map(|kind| DropDownOption::new(kind.key(), html! { translate.t(kind.label_key()) }, *kind == *draft_type))
            .collect::<Vec<_>>(),
    );

    let dialog_actions = DialogActions {
        left: Some(vec![DialogAction::new(
            "close",
            "LABEL.CANCEL",
            DialogResult::Cancel,
            Some("Cancel".to_string()),
            Some("secondary".to_string()),
        )]),
        right: vec![DialogAction::new(
            "submit",
            "LABEL.OK",
            DialogResult::Ok,
            Some("Accept".to_string()),
            Some("primary".to_string()),
        )
        .with_disabled(pattern_error_key.is_some())],
    };

    let dialog_title = if editing.is_some() { "LABEL.EDIT_EPG_STRATEGY" } else { "LABEL.ADD_EPG_STRATEGY" };

    let render_strategy_fields = || match *draft_type {
        StrategyKind::ChannelName => {
            let on_field = {
                let state = channel_name_state.clone();
                Callback::from(move |(_name, selection): (String, DropDownSelection)| {
                    if let Some(field) = selection_first(&selection).and_then(name_field_from_key) {
                        state.dispatch(ChannelNameStrategyFormAction::Field(field));
                    }
                })
            };
            let on_pattern = {
                let state = channel_name_state.clone();
                Callback::from(move |value: String| {
                    state.dispatch(ChannelNameStrategyFormAction::Pattern((!value.is_empty()).then_some(value)));
                })
            };
            html! {
                <>
                    { render_field_select("channel_name_field", channel_name_state.form.field, on_field) }
                    <div class="tp__form-field tp__form-field__text">
                        <Input
                            label={Some(translate.t("LABEL.PATTERN"))}
                            name="channel_name_pattern"
                            field_id={Some("NAMED_EPG_SOURCE.PATTERN".to_string())}
                            hint_key={Some("NAMED_EPG_SOURCE.PATTERN".to_string())}
                            value={channel_name_state.form.pattern.clone().unwrap_or_default()}
                            error={pattern_error_text.clone()}
                            on_change={Some(on_pattern)}
                        />
                    </div>
                    { edit_field_text_option!(channel_name_state, translate.t("LABEL.TITLE_TEMPLATE"), title, ChannelNameStrategyFormAction::Title, false, Some("NAMED_EPG_SOURCE.TITLE_TEMPLATE".to_string())) }
                    { edit_field_text_option!(channel_name_state, translate.t("LABEL.DESCRIPTION_TEMPLATE"), description, ChannelNameStrategyFormAction::Description, false, Some("NAMED_EPG_SOURCE.DESCRIPTION_TEMPLATE".to_string())) }
                    { edit_field_number_u8!(channel_name_state, translate.t("LABEL.BLOCK_HOURS"), block_hours, ChannelNameStrategyFormAction::BlockHours, Some("NAMED_EPG_SOURCE.BLOCK_HOURS".to_string())) }
                </>
            }
        }
        StrategyKind::NamePattern => {
            let on_field = {
                let state = name_pattern_state.clone();
                Callback::from(move |(_name, selection): (String, DropDownSelection)| {
                    if let Some(field) = selection_first(&selection).and_then(name_field_from_key) {
                        state.dispatch(NamePatternStrategyFormAction::Field(field));
                    }
                })
            };
            let on_pattern = {
                let state = name_pattern_state.clone();
                Callback::from(move |value: String| {
                    state.dispatch(NamePatternStrategyFormAction::Pattern(value));
                })
            };
            let on_tz_aliases = {
                let state = name_pattern_state.clone();
                Callback::from(move |entries: HashMap<String, String>| {
                    state.dispatch(NamePatternStrategyFormAction::TzAliases(entries.into_iter().collect()));
                })
            };
            let tz_entries: HashMap<String, String> =
                name_pattern_state.form.tz_aliases.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            html! {
                <>
                    { render_field_select("name_pattern_field", name_pattern_state.form.field, on_field) }
                    <div class="tp__form-field tp__form-field__text">
                        <Input
                            label={Some(translate.t("LABEL.PATTERN"))}
                            name="name_pattern_pattern"
                            field_id={Some("NAMED_EPG_SOURCE.PATTERN".to_string())}
                            hint_key={Some("NAMED_EPG_SOURCE.PATTERN".to_string())}
                            value={name_pattern_state.form.pattern.clone()}
                            required={true}
                            error={pattern_error_text.clone()}
                            on_change={Some(on_pattern)}
                        />
                    </div>
                    { edit_field_text!(name_pattern_state, translate.t("LABEL.TIME_FORMAT"), time_format, NamePatternStrategyFormAction::TimeFormat, false, Some("NAMED_EPG_SOURCE.TIME_FORMAT".to_string())) }
                    { edit_field_text_option!(name_pattern_state, translate.t("LABEL.DATE_FORMAT"), date_format, NamePatternStrategyFormAction::DateFormat, false, Some("NAMED_EPG_SOURCE.DATE_FORMAT".to_string())) }
                    { edit_field_text_option!(name_pattern_state, translate.t("LABEL.TIMEZONE"), timezone, NamePatternStrategyFormAction::Timezone, false, Some("NAMED_EPG_SOURCE.STRATEGY_TIMEZONE".to_string())) }
                    <KeyValueEditor
                        label={Some(translate.t("LABEL.TZ_ALIASES"))}
                        field_id={Some("NAMED_EPG_SOURCE.TZ_ALIASES".to_string())}
                        entries={tz_entries}
                        on_change={on_tz_aliases}
                        readonly={false}
                        key_placeholder={translate.t("LABEL.TZ_ABBREVIATION")}
                        value_placeholder={translate.t("LABEL.IANA_TIMEZONE")}
                    />
                    { edit_field_number_u16!(name_pattern_state, translate.t("LABEL.DURATION_MINUTES"), duration_minutes, NamePatternStrategyFormAction::DurationMinutes, Some("NAMED_EPG_SOURCE.DURATION_MINUTES".to_string())) }
                    { edit_field_text_option!(name_pattern_state, translate.t("LABEL.TITLE_TEMPLATE"), title, NamePatternStrategyFormAction::Title, false, Some("NAMED_EPG_SOURCE.TITLE_TEMPLATE".to_string())) }
                    { edit_field_text_option!(name_pattern_state, translate.t("LABEL.DESCRIPTION_TEMPLATE"), description, NamePatternStrategyFormAction::Description, false, Some("NAMED_EPG_SOURCE.DESCRIPTION_TEMPLATE".to_string())) }
                    { edit_field_text_option!(name_pattern_state, translate.t("LABEL.UPCOMING_TITLE"), upcoming_title, NamePatternStrategyFormAction::UpcomingTitle, false, Some("NAMED_EPG_SOURCE.UPCOMING_TITLE".to_string())) }
                    { edit_field_text_option!(name_pattern_state, translate.t("LABEL.ENDED_TITLE"), ended_title, NamePatternStrategyFormAction::EndedTitle, false, Some("NAMED_EPG_SOURCE.ENDED_TITLE".to_string())) }
                    { edit_field_number_u8!(name_pattern_state, translate.t("LABEL.FILLER_BLOCK_HOURS"), filler_block_hours, NamePatternStrategyFormAction::FillerBlockHours, Some("NAMED_EPG_SOURCE.FILLER_BLOCK_HOURS".to_string())) }
                </>
            }
        }
        StrategyKind::GapFill => {
            html! {
                <>
                    { edit_field_text!(gap_fill_state, translate.t("LABEL.TITLE_TEMPLATE"), title, GapFillStrategyFormAction::Title, false, Some("NAMED_EPG_SOURCE.TITLE_TEMPLATE".to_string())) }
                    { edit_field_text!(gap_fill_state, translate.t("LABEL.DESCRIPTION_TEMPLATE"), description, GapFillStrategyFormAction::Description, false, Some("NAMED_EPG_SOURCE.DESCRIPTION_TEMPLATE".to_string())) }
                    { edit_field_number_u8!(gap_fill_state, translate.t("LABEL.BLOCK_HOURS"), block_hours, GapFillStrategyFormAction::BlockHours, Some("NAMED_EPG_SOURCE.BLOCK_HOURS".to_string())) }
                    { edit_field_number_u16!(gap_fill_state, translate.t("LABEL.MIN_GAP_MINUTES"), min_gap_minutes, GapFillStrategyFormAction::MinGapMinutes, Some("NAMED_EPG_SOURCE.MIN_GAP_MINUTES".to_string())) }
                </>
            }
        }
    };

    html! {
        <div class="tp__epg-strategy-editor">
            if !readonly {
                <div class="tp__epg-strategy-editor__toolbar">
                    <TextButton name="add_epg_strategy" icon="Add" class="primary"
                        title={translate.t("LABEL.ADD_EPG_STRATEGY")} onclick={open_add} />
                </div>
            }
            <Table<EpgStrategyDto> definition={table_definition} />
            if *dialog_open && !readonly {
                {{
                    let dialog = html! {
                        <ContentDialog
                            content={html! {
                                <div class="tp__epg-strategy-editor__dialog">
                                    <h2>{ translate.t(dialog_title) }</h2>
                                    <div class="tp__epg-strategy-editor__dialog-body">
                                        { config_field_child!(translate.t("LABEL.TYPE"), "NAMED_EPG_SOURCE.STRATEGIES", {
                                            html! {
                                                <Select
                                                    name="epg_strategy_type"
                                                    aria_label={Some(translate.t("LABEL.TYPE"))}
                                                    multi_select={false}
                                                    options={type_options}
                                                    on_select={on_type_select}
                                                />
                                            }
                                        }) }
                                        { render_strategy_fields() }
                                    </div>
                                </div>
                            }}
                            actions={dialog_actions}
                            close_on_backdrop_click={false}
                            close_on_confirm={false}
                            on_confirm={handle_dialog_result}
                        />
                    };
                    if let Some(body) = window().and_then(|win| win.document()).and_then(|document| document.body()) {
                        create_portal(dialog, body.into())
                    } else {
                        dialog
                    }
                }}
            }
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::{strategy_pattern_error, strategy_summary, upsert_strategy, StrategyKind};
    use shared::model::{ChannelNameStrategyDto, EpgStrategyDto, GapFillStrategyDto, NamePatternStrategyDto};

    #[test]
    fn strategy_pattern_error_checks_regex_per_kind() {
        assert_eq!(strategy_pattern_error(StrategyKind::ChannelName, None, ""), None);
        assert_eq!(strategy_pattern_error(StrategyKind::ChannelName, Some("  "), ""), None);
        assert_eq!(
            strategy_pattern_error(StrategyKind::ChannelName, Some("("), ""),
            Some("MESSAGES.EPG_SOURCE_PATTERN_INVALID")
        );
        assert_eq!(strategy_pattern_error(StrategyKind::ChannelName, Some("^24/7"), ""), None);

        assert_eq!(
            strategy_pattern_error(StrategyKind::NamePattern, None, ""),
            Some("MESSAGES.EPG_SOURCE_PATTERN_INVALID")
        );
        assert_eq!(
            strategy_pattern_error(StrategyKind::NamePattern, None, "("),
            Some("MESSAGES.EPG_SOURCE_PATTERN_INVALID")
        );
        assert_eq!(strategy_pattern_error(StrategyKind::NamePattern, None, r"(?<start>\d+:\d+)"), None);

        assert_eq!(strategy_pattern_error(StrategyKind::GapFill, Some("("), ""), None);
    }

    #[test]
    fn upsert_strategy_replaces_edited_or_appends() {
        let mut list = vec![EpgStrategyDto::ChannelName(ChannelNameStrategyDto::default())];
        upsert_strategy(&mut list, None, EpgStrategyDto::GapFill(GapFillStrategyDto::default()));
        assert_eq!(list.len(), 2);
        let replacement = EpgStrategyDto::NamePattern(Box::new(NamePatternStrategyDto {
            pattern: r"(?<start>\d+)".into(),
            ..Default::default()
        }));
        upsert_strategy(&mut list, Some(0), replacement);
        assert!(matches!(list[0], EpgStrategyDto::NamePattern(_)));
    }

    #[test]
    fn strategy_summary_formats_each_variant() {
        assert_eq!(strategy_summary(&EpgStrategyDto::ChannelName(ChannelNameStrategyDto::default())), "{name} (1h)");
        assert_eq!(
            strategy_summary(&EpgStrategyDto::NamePattern(Box::new(NamePatternStrategyDto {
                pattern: r"(?<start>\d+)".into(),
                duration_minutes: 90,
                ..Default::default()
            }))),
            r"(?<start>\d+) (90m)"
        );
        assert_eq!(
            strategy_summary(&EpgStrategyDto::GapFill(GapFillStrategyDto::default())),
            "No programme entry (4h)"
        );
    }
}
