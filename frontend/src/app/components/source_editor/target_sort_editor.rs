//! Editor for a target's `sort` block: the `match_as_ascii` switch, the
//! ordered rule list, and the read-only plugin strategy when one is set.

use super::list_ops::{delete_at, filter_error, list_to_option, move_down, move_up};
use crate::{
    app::components::{
        define_table_columns, input::Input, make_translated_header_callback, selection_first, ContentDialog,
        DropDownOption, DropDownSelection, FilterInput, IconButton, Select, Table, TableDefinition, TextButton,
        ToggleSwitch,
    },
    config_field_child,
    i18n::use_translation,
    model::{DialogAction, DialogActions, DialogResult},
};
use shared::{
    foundation::apply_templates_to_pattern,
    model::{
        ConfigSortDto, ConfigSortRuleDto, ItemField, PatternTemplate, PluginRef, SortOrder, SortTarget, TemplateValue,
        REGEX_CACHE,
    },
};
use std::{rc::Rc, str::FromStr};
use web_sys::window;
use yew::{create_portal, prelude::*};

define_table_columns! {
    enum SortColumn {
        Actions => ("actions", "TABLE_COLUMNS.ACTIONS") {
            can_hide: false,
            content: false,
            header_label: Some("LABEL.EMPTY"),
        },
        Target => ("target", "LABEL.SORT_TARGET") { can_hide: false },
        Field => ("field", "LABEL.FIELD") { can_hide: false },
        Order => ("order", "LABEL.ORDER") { can_hide: false },
        Filter => ("filter", "LABEL.FILTER") { can_hide: false },
    }
}

/// Fields a channel sort rule may use, in picker order.
pub const CHANNEL_SORT_FIELDS: [ItemField; 5] =
    [ItemField::Title, ItemField::Name, ItemField::Caption, ItemField::Url, ItemField::Quality];

/// The save shape of the whole `sort` block: no rules, no strategy and
/// `match_as_ascii` off is stored as absent.
pub fn sort_to_option(sort: ConfigSortDto) -> Option<ConfigSortDto> {
    if sort.rules.is_empty() && sort.strategy.is_none() && !sort.match_as_ascii {
        None
    } else {
        Some(sort)
    }
}

/// `current` with its rules replaced; `match_as_ascii` and `strategy`
/// stay as they are.
pub fn with_rules(current: &Option<ConfigSortDto>, rules: Vec<ConfigSortRuleDto>) -> Option<ConfigSortDto> {
    let mut sort = current.clone().unwrap_or_default();
    sort.rules = rules;
    sort_to_option(sort)
}

/// The error for one sequence entry, resolved and compiled exactly like
/// the sort rule prepare in shared does it. An unknown `!NAME!`
/// placeholder stays literal there, so it is not an error.
pub fn sequence_entry_error(entry: &str, templates: Option<&[PatternTemplate]>) -> Option<String> {
    let resolved = match apply_templates_to_pattern(entry, templates, true) {
        Ok(TemplateValue::Single(value)) => vec![value],
        Ok(TemplateValue::Multi(values)) => values,
        Err(err) => return Some(err.to_string()),
    };
    resolved.iter().find_map(|pattern| match REGEX_CACHE.get_or_compile(pattern) {
        Ok(_) => None,
        Err(err) => Some(format!("{pattern} {err}")),
    })
}

/// The fields the dialog offers for `target`, with a field outside the
/// channel list kept first so existing rules stay editable.
pub fn sort_field_options(target: SortTarget, current: ItemField) -> Vec<ItemField> {
    if target == SortTarget::Group {
        return vec![ItemField::Group];
    }
    let mut fields = CHANNEL_SORT_FIELDS.to_vec();
    if !fields.contains(&current) {
        fields.insert(0, current);
    }
    fields
}

/// The field and touched flag after a target selection: a selection that moves
/// the shown field counts as touching it, so a round trip keeps the shown field.
pub fn field_after_target_selection(current: ItemField, target: SortTarget, touched: bool) -> (ItemField, bool) {
    let next = field_after_target_change(current, target);
    (next, touched || next != current)
}

/// The field a dialog switching `target` starts from: `Group` for group
/// rules, and the channel default when coming from `Group`.
pub fn field_after_target_change(current: ItemField, target: SortTarget) -> ItemField {
    match target {
        SortTarget::Group => ItemField::Group,
        SortTarget::Channel => {
            if current == ItemField::Group {
                ItemField::Title
            } else {
                current
            }
        }
    }
}

/// The rule a dialog save writes. A field the user never touched keeps
/// the saved rule's field, even where the dialog showed it fixed to
/// `Group`; a sequence nobody touched keeps its saved shape too, so
/// `sequence: []` and no sequence both survive an untouched dialog.
#[allow(clippy::too_many_arguments)]
pub fn saved_rule(
    original: Option<&ConfigSortRuleDto>,
    target: SortTarget,
    draft_field: ItemField,
    field_touched: bool,
    order: SortOrder,
    natural: bool,
    filter: String,
    sequence_entries: &[String],
    sequence_touched: bool,
) -> ConfigSortRuleDto {
    let field = if field_touched {
        draft_field
    } else {
        match original {
            Some(rule) if rule.target == target => rule.field,
            Some(rule) => field_after_target_change(rule.field, target),
            None => draft_field,
        }
    };
    let sequence = if sequence_touched {
        list_to_option(sequence_entries.to_vec())
    } else {
        original.and_then(|rule| rule.sequence.clone())
    };
    ConfigSortRuleDto { target, field, order, natural, sequence, filter, t_sequence: None, t_filter: None }
}

/// The sequence with the text that is still in the entry field, so OK keeps an entry nobody added with its own button.
pub fn sequence_with_pending(entries: &[String], editing: Option<usize>, text: &str) -> Vec<String> {
    let mut entries = entries.to_vec();
    if !text.trim().is_empty() {
        match editing.and_then(|index| entries.get_mut(index)) {
            Some(entry) => *entry = text.to_string(),
            None => entries.push(text.to_string()),
        }
    }
    entries
}

/// Replace the rule at `editing`, or append when there is no edited rule.
pub fn upsert_rule(rules: &mut Vec<ConfigSortRuleDto>, editing: Option<usize>, rule: ConfigSortRuleDto) {
    match editing {
        Some(index) => {
            if let Some(current) = rules.get_mut(index) {
                *current = rule;
            }
        }
        None => rules.push(rule),
    }
}

fn order_from_value(value: &str) -> Option<SortOrder> {
    match value {
        "asc" => Some(SortOrder::Asc),
        "desc" => Some(SortOrder::Desc),
        "none" => Some(SortOrder::None),
        _ => None,
    }
}

#[derive(Properties, Clone, PartialEq)]
pub struct TargetSortEditorProps {
    #[prop_or_default]
    pub sort: Option<ConfigSortDto>,
    #[prop_or_else(Callback::noop)]
    pub on_change: Callback<Option<ConfigSortDto>>,
    #[prop_or(true)]
    pub readonly: bool,
    #[prop_or_default]
    pub templates: Option<Vec<PatternTemplate>>,
}

impl TargetSortEditorProps {
    fn rules(&self) -> Vec<ConfigSortRuleDto> { self.sort.as_ref().map_or_else(Vec::new, |sort| sort.rules.clone()) }
}

#[component]
pub fn TargetSortEditor(props: &TargetSortEditorProps) -> Html {
    let translate = use_translation();
    let rules = props.rules();
    let on_change = props.on_change.clone();
    let readonly = props.readonly;
    let templates = props.templates.clone();
    let strategy: Option<PluginRef> = props.sort.as_ref().and_then(|sort| sort.strategy.clone());

    let dialog_open = use_state(|| false);
    let editing = use_state(|| None::<usize>);
    let original_rule = use_state(|| None::<ConfigSortRuleDto>);
    let draft_target = use_state(|| SortTarget::Channel);
    let draft_field = use_state(|| ItemField::Title);
    let draft_field_touched = use_state(|| false);
    let draft_order = use_state(|| SortOrder::Asc);
    let draft_natural = use_state(|| false);
    let draft_filter = use_state(String::new);
    let draft_sequence = use_state(Vec::<String>::new);
    let draft_sequence_touched = use_state(|| false);
    let seq_text = use_state(String::new);
    let seq_editing = use_state(|| None::<usize>);

    let emit_sort = {
        let on_change = on_change.clone();
        let current = props.sort.clone();
        move |next: Option<ConfigSortDto>| {
            if current != next {
                on_change.emit(next);
            }
        }
    };

    let open_add = {
        let dialog_open = dialog_open.clone();
        let editing = editing.clone();
        let original_rule = original_rule.clone();
        let draft_target = draft_target.clone();
        let draft_field = draft_field.clone();
        let draft_field_touched = draft_field_touched.clone();
        let draft_order = draft_order.clone();
        let draft_natural = draft_natural.clone();
        let draft_filter = draft_filter.clone();
        let draft_sequence = draft_sequence.clone();
        let draft_sequence_touched = draft_sequence_touched.clone();
        let seq_text = seq_text.clone();
        let seq_editing = seq_editing.clone();
        Callback::from(move |_: String| {
            editing.set(None);
            original_rule.set(None);
            draft_target.set(SortTarget::Channel);
            draft_field.set(ItemField::Title);
            draft_field_touched.set(false);
            draft_order.set(SortOrder::Asc);
            draft_natural.set(false);
            draft_filter.set(r#"Group ~ ".*""#.to_string());
            draft_sequence.set(Vec::new());
            draft_sequence_touched.set(false);
            seq_text.set(String::new());
            seq_editing.set(None);
            dialog_open.set(true);
        })
    };

    let open_edit = {
        let dialog_open = dialog_open.clone();
        let editing = editing.clone();
        let original_rule = original_rule.clone();
        let draft_target = draft_target.clone();
        let draft_field = draft_field.clone();
        let draft_field_touched = draft_field_touched.clone();
        let draft_order = draft_order.clone();
        let draft_natural = draft_natural.clone();
        let draft_filter = draft_filter.clone();
        let draft_sequence = draft_sequence.clone();
        let draft_sequence_touched = draft_sequence_touched.clone();
        let seq_text = seq_text.clone();
        let seq_editing = seq_editing.clone();
        let rules = rules.clone();
        Callback::from(move |index: usize| {
            if let Some(rule) = rules.get(index) {
                editing.set(Some(index));
                original_rule.set(Some(rule.clone()));
                draft_target.set(rule.target);
                draft_field.set(rule.field);
                draft_field_touched.set(false);
                draft_order.set(rule.order);
                draft_natural.set(rule.natural);
                draft_filter.set(rule.filter.clone());
                draft_sequence.set(rule.sequence.clone().unwrap_or_default());
                draft_sequence_touched.set(false);
                seq_text.set(String::new());
                seq_editing.set(None);
                dialog_open.set(true);
            }
        })
    };

    let filter_err = filter_error(&draft_filter, templates.as_deref());
    let sequence_has_error = sequence_with_pending(&draft_sequence, *seq_editing, &seq_text)
        .iter()
        .any(|entry| sequence_entry_error(entry, templates.as_deref()).is_some());
    let dialog_blocked = filter_err.is_some() || sequence_has_error;

    let handle_dialog_result = {
        let dialog_open = dialog_open.clone();
        let editing = editing.clone();
        let original_rule = original_rule.clone();
        let draft_target = draft_target.clone();
        let draft_field = draft_field.clone();
        let draft_field_touched = draft_field_touched.clone();
        let draft_order = draft_order.clone();
        let draft_natural = draft_natural.clone();
        let draft_filter = draft_filter.clone();
        let draft_sequence = draft_sequence.clone();
        let draft_sequence_touched = draft_sequence_touched.clone();
        let seq_editing = seq_editing.clone();
        let seq_text = seq_text.clone();
        let templates = templates.clone();
        let emit_sort = emit_sort.clone();
        let current_sort = props.sort.clone();
        let rules = rules.clone();
        Callback::from(move |result: DialogResult| {
            if result != DialogResult::Ok {
                dialog_open.set(false);
                return;
            }
            let sequence = sequence_with_pending(&draft_sequence, *seq_editing, &seq_text);
            if filter_error(&draft_filter, templates.as_deref()).is_some()
                || sequence.iter().any(|entry| sequence_entry_error(entry, templates.as_deref()).is_some())
            {
                return;
            }
            let rule = saved_rule(
                original_rule.as_ref(),
                *draft_target,
                *draft_field,
                *draft_field_touched,
                *draft_order,
                *draft_natural,
                (*draft_filter).clone(),
                &sequence,
                *draft_sequence_touched || sequence != *draft_sequence,
            );
            let mut updated = rules.clone();
            upsert_rule(&mut updated, *editing, rule);
            emit_sort(with_rules(&current_sort, updated));
            dialog_open.set(false);
        })
    };

    let on_match_as_ascii = {
        let current = props.sort.clone();
        let emit_sort = emit_sort.clone();
        Callback::from(move |value: bool| {
            let mut sort = current.clone().unwrap_or_default();
            sort.match_as_ascii = value;
            emit_sort(sort_to_option(sort));
        })
    };

    let on_target_select = {
        let draft_target = draft_target.clone();
        let draft_field = draft_field.clone();
        let draft_field_touched = draft_field_touched.clone();
        Callback::from(move |(_name, selection): (String, DropDownSelection)| {
            if let Some(value) = selection_first(&selection) {
                if let Ok(target) = SortTarget::from_str(value) {
                    let (next_field, next_touched) =
                        field_after_target_selection(*draft_field, target, *draft_field_touched);
                    draft_field.set(next_field);
                    draft_field_touched.set(next_touched);
                    draft_target.set(target);
                }
            }
        })
    };

    let on_field_select = {
        let draft_field = draft_field.clone();
        let draft_field_touched = draft_field_touched.clone();
        Callback::from(move |(_name, selection): (String, DropDownSelection)| {
            if let Some(value) = selection_first(&selection) {
                if let Ok(field) = ItemField::from_str(value) {
                    draft_field.set(field);
                    draft_field_touched.set(true);
                }
            }
        })
    };

    let on_order_select = {
        let draft_order = draft_order.clone();
        Callback::from(move |(_name, selection): (String, DropDownSelection)| {
            if let Some(value) = selection_first(&selection) {
                if let Some(order) = order_from_value(value) {
                    draft_order.set(order);
                }
            }
        })
    };

    let on_natural_change = {
        let draft_natural = draft_natural.clone();
        Callback::from(move |value: bool| draft_natural.set(value))
    };

    let on_filter_change = {
        let draft_filter = draft_filter.clone();
        Callback::from(move |value: Option<String>| draft_filter.set(value.unwrap_or_default()))
    };

    let on_seq_text_change = {
        let seq_text = seq_text.clone();
        Callback::from(move |value: String| seq_text.set(value))
    };

    let apply_seq_entry = {
        let draft_sequence = draft_sequence.clone();
        let draft_sequence_touched = draft_sequence_touched.clone();
        let seq_text = seq_text.clone();
        let seq_editing = seq_editing.clone();
        Callback::from(move |_: String| {
            let text = (*seq_text).clone();
            if text.trim().is_empty() {
                return;
            }
            let mut updated = (*draft_sequence).clone();
            match *seq_editing {
                Some(index) => {
                    if let Some(entry) = updated.get_mut(index) {
                        *entry = text;
                    }
                }
                None => updated.push(text),
            }
            draft_sequence.set(updated);
            draft_sequence_touched.set(true);
            seq_text.set(String::new());
            seq_editing.set(None);
        })
    };

    let cancel_seq_edit = {
        let seq_text = seq_text.clone();
        let seq_editing = seq_editing.clone();
        Callback::from(move |_: String| {
            seq_text.set(String::new());
            seq_editing.set(None);
        })
    };

    let seq_text_error = if seq_text.trim().is_empty() {
        None
    } else {
        sequence_entry_error(&seq_text, templates.as_deref())
            .map(|detail| format!("{} {detail}", translate.t("LABEL.SORT_SEQUENCE_INVALID")))
    };

    let render_data_cell = {
        let translator = translate.clone();
        let open_edit = open_edit.clone();
        let current_sort = props.sort.clone();
        let rules = rules.clone();
        let rule_count = rules.len();
        let emit_sort_cell = emit_sort.clone();
        Callback::<(usize, usize, Rc<ConfigSortRuleDto>), Html>::from(
            move |(row, col, item): (usize, usize, Rc<ConfigSortRuleDto>)| match SortColumn::from_index(col) {
                Some(SortColumn::Actions) => {
                    if readonly {
                        html! {}
                    } else {
                        let make_list_cb = |op: fn(&mut Vec<ConfigSortRuleDto>, usize)| {
                            let rules = rules.clone();
                            let current_sort = current_sort.clone();
                            let emit_sort_cb = emit_sort_cell.clone();
                            Callback::from(move |(_name, _event): (String, MouseEvent)| {
                                let mut updated = rules.clone();
                                op(&mut updated, row);
                                emit_sort_cb(with_rules(&current_sort, updated));
                            })
                        };
                        let edit_cb = {
                            let open_edit = open_edit.clone();
                            Callback::from(move |(_name, _event): (String, MouseEvent)| open_edit.emit(row))
                        };
                        html! {
                            <div class="tp__target-sort-editor__actions">
                                <IconButton name={format!("edit-sort-{row}")} icon="Edit"
                                    hint={translator.t("LABEL.EDIT")} onclick={edit_cb} />
                                <IconButton name={format!("move-up-sort-{row}")} icon="ArrowUp"
                                    hint={translator.t("LABEL.MOVE_UP")} aria_disabled={row == 0}
                                    onclick={make_list_cb(|items, index| move_up(items, index))} />
                                <IconButton name={format!("move-down-sort-{row}")} icon="ArrowDown"
                                    hint={translator.t("LABEL.MOVE_DOWN")} aria_disabled={row + 1 >= rule_count}
                                    onclick={make_list_cb(|items, index| move_down(items, index))} />
                                <IconButton name={format!("delete-sort-{row}")} icon="Delete"
                                    hint={translator.t("LABEL.DELETE")} onclick={make_list_cb(delete_at)} />
                            </div>
                        }
                    }
                }
                Some(SortColumn::Target) => html! { item.target.as_str().to_string() },
                Some(SortColumn::Field) => html! { item.field.to_string() },
                Some(SortColumn::Order) => html! { item.order.as_str().to_string() },
                Some(SortColumn::Filter) => html! { item.filter.clone() },
                None => html! {},
            },
        )
    };

    let table_definition = {
        let items =
            if rules.is_empty() { None } else { Some(Rc::new(rules.iter().cloned().map(Rc::new).collect::<Vec<_>>())) };
        Rc::new(TableDefinition::<ConfigSortRuleDto> {
            table_id: "target.sort_rules".into(),
            columns: Rc::new(SortColumn::columns()),
            row_key: Callback::from(|(index, _item): (usize, Rc<ConfigSortRuleDto>)| index.to_string().into()),
            items,
            on_sort: Callback::noop(),
            render_header_cell: make_translated_header_callback(translate.clone(), |index| {
                SortColumn::from_index(index).map(SortColumn::header_label)
            }),
            render_data_cell,
        })
    };

    let target_options = Rc::new(
        [SortTarget::Group, SortTarget::Channel]
            .into_iter()
            .map(|target| {
                DropDownOption::new(
                    target.as_str(),
                    html! { translate.t(if target == SortTarget::Group { "LABEL.GROUP" } else { "LABEL.CHANNEL" }) },
                    *draft_target == target,
                )
            })
            .collect::<Vec<_>>(),
    );
    let field_options = Rc::new(
        sort_field_options(*draft_target, *draft_field)
            .iter()
            .map(|field| {
                DropDownOption::new(
                    field.as_ref(),
                    html! { field.to_string() },
                    *field == *draft_field || (*draft_target == SortTarget::Group && *field == ItemField::Group),
                )
            })
            .collect::<Vec<_>>(),
    );
    let order_options = Rc::new(
        [
            (SortOrder::Asc, "LABEL.SORT_ORDER_ASC"),
            (SortOrder::Desc, "LABEL.SORT_ORDER_DESC"),
            (SortOrder::None, "LABEL.SORT_ORDER_NONE"),
        ]
        .into_iter()
        .map(|(order, key)| DropDownOption::new(order.as_str(), html! { translate.t(key) }, *draft_order == order))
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
        .with_disabled(dialog_blocked)],
    };

    let dialog_title = if editing.is_some() { "LABEL.EDIT_SORT_RULE" } else { "LABEL.ADD_SORT_RULE" };
    let filter_error_text =
        filter_err.as_ref().map(|detail| format!("{} {detail}", translate.t("LABEL.FILTER_INVALID")));
    let match_as_ascii = props.sort.as_ref().is_some_and(|sort| sort.match_as_ascii);

    html! {
        <div class="tp__target-sort-editor">
            <div class="tp__form-field tp__form-field__bool">
                <ToggleSwitch value={match_as_ascii} readonly={readonly} on_change={on_match_as_ascii} />
                <crate::app::components::FieldLabel
                    label={translate.t("LABEL.MATCH_AS_ASCII")}
                    field_id={"CONFIG_SORT.MATCH_AS_ASCII".to_string()}
                    hint_key={Some("TARGET_FORM.SORT_MATCH_AS_ASCII".to_string())}
                />
            </div>
            if let Some(strategy) = &strategy {
                { config_field_child!(translate.t("LABEL.STRATEGY"), "CONFIG_SORT.STRATEGY", "TARGET_FORM.SORT_STRATEGY", {
                    html! { <span class="tp__form-field__value">{ strategy.to_string() }</span> }
                }) }
            }
            if !readonly {
                <div class="tp__target-sort-editor__toolbar">
                    <TextButton name="add_sort_rule" icon="Add" class="primary"
                        title={translate.t("LABEL.ADD_SORT_RULE")} onclick={open_add} />
                </div>
            }
            <Table<ConfigSortRuleDto> definition={table_definition} />
            if *dialog_open && !readonly {
                {{
                    let dialog = html! {
                        <ContentDialog
                            content={html! {
                                <div class="tp__target-sort-editor__dialog">
                                    <h2>{ translate.t(dialog_title) }</h2>
                                    { config_field_child!(translate.t("LABEL.SORT_TARGET"), "TARGET_FORM.SORT_RULE_TARGET", "TARGET_FORM.SORT_RULE_TARGET", {
                                        html! {
                                            <Select
                                                name={"sort_target"} aria_label={Some(translate.t("LABEL.SORT_TARGET"))}
                                                multi_select={false}
                                                options={target_options}
                                                on_select={on_target_select}
                                            />
                                        }
                                    }) }
                                    { config_field_child!(translate.t("LABEL.FIELD"), "TARGET_FORM.SORT_RULE_FIELD", "TARGET_FORM.SORT_RULE_FIELD", {
                                        html! {
                                            <Select
                                                name={"sort_field"} aria_label={Some(translate.t("LABEL.FIELD"))}
                                                multi_select={false}
                                                options={field_options}
                                                on_select={on_field_select}
                                                readonly={*draft_target == SortTarget::Group}
                                            />
                                        }
                                    }) }
                                    { config_field_child!(translate.t("LABEL.ORDER"), "TARGET_FORM.SORT_RULE_ORDER", "TARGET_FORM.SORT_RULE_ORDER", {
                                        html! {
                                            <Select
                                                name={"sort_order"} aria_label={Some(translate.t("LABEL.ORDER"))}
                                                multi_select={false}
                                                options={order_options}
                                                on_select={on_order_select}
                                            />
                                        }
                                    }) }
                                    <div class="tp__form-field tp__form-field__bool">
                                        <ToggleSwitch value={*draft_natural} readonly={false} on_change={on_natural_change} />
                                        <crate::app::components::FieldLabel
                                            label={translate.t("LABEL.NATURAL_SORT")}
                                            field_id={"TARGET_FORM.SORT_RULE_NATURAL".to_string()}
                                            hint_key={Some("TARGET_FORM.SORT_RULE_NATURAL".to_string())}
                                        />
                                    </div>
                                    { config_field_child!(translate.t("LABEL.FILTER"), "TARGET_FORM.SORT_RULE_FILTER", "TARGET_FORM.SORT_RULE_FILTER", {
                                        html! {
                                            <div class="tp__target-sort-editor__filter">
                                                <FilterInput filter={Some((*draft_filter).clone())} on_change={on_filter_change} />
                                                if let Some(message) = &filter_error_text {
                                                    <span class="tp__target-sort-editor__error">{ message.clone() }</span>
                                                }
                                            </div>
                                        }
                                    }) }
                                    <div class="tp__target-sort-editor__sequence">
                                        { config_field_child!(translate.t("LABEL.SEQUENCE"), "TARGET_FORM.SORT_RULE_SEQUENCE", "TARGET_FORM.SORT_RULE_SEQUENCE", {
                                            html! {
                                                <div class="tp__target-sort-editor__sequence-body">
                                                    <Input
                                                        label={Some(translate.t("LABEL.SEQUENCE_ENTRY"))}
                                                        name={"sort_sequence_entry".to_string()}
                                                        value={(*seq_text).clone()}
                                                        hint_key={Some("TARGET_FORM.SORT_RULE_SEQUENCE".to_string())}
                                                        error={seq_text_error.clone()}
                                                        on_change={Some(on_seq_text_change)}
                                                    />
                                                    <div class="tp__target-sort-editor__sequence-actions">
                                                        if seq_editing.is_some() {
                                                            <TextButton name="save_sequence_entry" class="primary"
                                                                title={translate.t("LABEL.SAVE_SEQUENCE_ENTRY")} onclick={apply_seq_entry}
                                                                disabled={seq_text.trim().is_empty() || seq_text_error.is_some()} />
                                                            <TextButton name="cancel_sequence_entry" class="secondary"
                                                                title={translate.t("LABEL.CANCEL")} onclick={cancel_seq_edit} />
                                                        } else {
                                                            <TextButton name="add_sequence_entry" icon="Add" class="primary"
                                                                title={translate.t("LABEL.ADD_SEQUENCE_ENTRY")} onclick={apply_seq_entry}
                                                                disabled={seq_text.trim().is_empty() || seq_text_error.is_some()} />
                                                        }
                                                    </div>
                                                    <div class="tp__target-sort-editor__sequence-list">
                                                    { for draft_sequence.iter().enumerate().map(|(index, entry)| {
                                                        let entry_error = sequence_entry_error(entry, templates.as_deref());
                                                        let on_edit = {
                                                            let seq_text = seq_text.clone();
                                                            let seq_editing = seq_editing.clone();
                                                            let entry = entry.clone();
                                                            Callback::from(move |(_name, _event): (String, MouseEvent)| {
                                                                seq_text.set(entry.clone());
                                                                seq_editing.set(Some(index));
                                                            })
                                                        };
                                                        let sequence_count = draft_sequence.len();
                                                        let make_seq_cb = |op: fn(&mut Vec<String>, usize)| {
                                                            let draft_sequence = draft_sequence.clone();
                                                            let draft_sequence_touched = draft_sequence_touched.clone();
                                                            let seq_text = seq_text.clone();
                                                            let seq_editing = seq_editing.clone();
                                                            Callback::from(move |(_name, _event): (String, MouseEvent)| {
                                                                let mut updated = (*draft_sequence).clone();
                                                                op(&mut updated, index);
                                                                draft_sequence.set(updated);
                                                                draft_sequence_touched.set(true);
                                                                seq_text.set(String::new());
                                                                seq_editing.set(None);
                                                            })
                                                        };
                                                        html! {
                                                            <div key={format!("{index}-{entry}")} class="tp__target-sort-editor__sequence-row">
                                                                <span class={if entry_error.is_some() { "tp__target-sort-editor__error" } else { "" }}>{ entry.clone() }</span>
                                                                <IconButton name={format!("sequence-edit-{index}")} icon="Edit"
                                                                    hint={translate.t("LABEL.EDIT")} onclick={on_edit} />
                                                                <IconButton name={format!("sequence-up-{index}")} icon="ArrowUp"
                                                                    hint={translate.t("LABEL.MOVE_UP")} aria_disabled={index == 0}
                                                                    onclick={make_seq_cb(|items, index| move_up(items, index))} />
                                                                <IconButton name={format!("sequence-down-{index}")} icon="ArrowDown"
                                                                    hint={translate.t("LABEL.MOVE_DOWN")} aria_disabled={index + 1 >= sequence_count}
                                                                    onclick={make_seq_cb(|items, index| move_down(items, index))} />
                                                                <IconButton name={format!("sequence-delete-{index}")} icon="Delete"
                                                                    hint={translate.t("LABEL.DELETE")} onclick={make_seq_cb(delete_at)} />
                                                            </div>
                                                        }
                                                    }) }
                                                    </div>
                                                </div>
                                            }
                                        }) }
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
    use super::{
        field_after_target_change, field_after_target_selection, saved_rule, sequence_entry_error,
        sequence_with_pending, sort_field_options, sort_to_option, upsert_rule, with_rules, CHANNEL_SORT_FIELDS,
    };
    use shared::model::{
        ConfigSortDto, ConfigSortRuleDto, ItemField, PatternTemplate, SortOrder, SortTarget, TemplateValue,
    };

    fn rule(target: SortTarget, field: ItemField, sequence: Option<Vec<String>>) -> ConfigSortRuleDto {
        ConfigSortRuleDto {
            target,
            field,
            order: SortOrder::Asc,
            natural: false,
            sequence,
            filter: "Group ~ \".*\"".to_string(),
            t_sequence: None,
            t_filter: None,
        }
    }

    fn template(value: TemplateValue) -> PatternTemplate {
        PatternTemplate { name: "P".to_string(), value, placeholder: "!P!".to_string() }
    }

    #[test]
    fn ok_keeps_the_text_of_the_sequence_field() {
        let entries = ["a".to_string(), "b".to_string()];
        assert_eq!(sequence_with_pending(&entries, None, " "), entries);
        assert_eq!(sequence_with_pending(&entries, None, "c"), ["a", "b", "c"]);
        assert_eq!(sequence_with_pending(&entries, Some(0), "c"), ["c", "b"]);
    }

    #[test]
    fn empty_sort_becomes_none_but_strategy_or_ascii_keeps_it() {
        assert_eq!(sort_to_option(ConfigSortDto::default()), None);
        let ascii = ConfigSortDto { match_as_ascii: true, ..Default::default() };
        assert_eq!(sort_to_option(ascii.clone()), Some(ascii));
        let strategy: ConfigSortDto =
            serde_json::from_value(serde_json::json!({"strategy": "plugin:my-sorter"})).unwrap();
        assert_eq!(sort_to_option(strategy.clone()), Some(strategy));
        let with_rule =
            ConfigSortDto { rules: vec![rule(SortTarget::Channel, ItemField::Title, None)], ..Default::default() };
        assert_eq!(sort_to_option(with_rule.clone()), Some(with_rule));
    }

    #[test]
    fn with_rules_keeps_strategy_and_match_as_ascii() {
        let current: Option<ConfigSortDto> =
            serde_json::from_value(serde_json::json!({"match_as_ascii": true, "strategy": "plugin:my-sorter"})).ok();
        let kept = with_rules(&current, vec![rule(SortTarget::Group, ItemField::Group, None)]).unwrap();
        assert!(kept.match_as_ascii);
        assert_eq!(kept.strategy.as_ref().map(std::string::ToString::to_string), Some("plugin:my-sorter".to_string()));
        assert_eq!(kept.rules.len(), 1);
        let emptied = with_rules(&current, Vec::new()).unwrap();
        assert_eq!(emptied.rules.len(), 0);
        assert!(emptied.strategy.is_some());
        assert_eq!(with_rules(&None, Vec::new()), None);
    }

    #[test]
    fn sequence_entry_error_checks_the_compiled_regex() {
        assert_eq!(sequence_entry_error("^DE", None), None);
        assert!(sequence_entry_error("^(", None).is_some());
        assert_eq!(sequence_entry_error("!NOPE!", None), None);
        let single = vec![template(TemplateValue::Single("^US".to_string()))];
        assert_eq!(sequence_entry_error("!P! (.*)", Some(&single)), None);
        let broken = vec![template(TemplateValue::Single("^(".to_string()))];
        assert!(sequence_entry_error("!P!", Some(&broken)).is_some());
        let multi = vec![template(TemplateValue::Multi(vec!["^DE".to_string(), "^(".to_string()]))];
        assert!(sequence_entry_error("!P!", Some(&multi)).is_some());
        let multi_ok = vec![template(TemplateValue::Multi(vec!["^DE".to_string(), "^US".to_string()]))];
        assert_eq!(sequence_entry_error("!P!", Some(&multi_ok)), None);
    }

    #[test]
    fn field_options_fix_group_and_keep_unknown_channel_fields() {
        assert_eq!(sort_field_options(SortTarget::Group, ItemField::Title), [ItemField::Group]);
        assert_eq!(sort_field_options(SortTarget::Channel, ItemField::Title), CHANNEL_SORT_FIELDS);
        let mut expected = vec![ItemField::Genre];
        expected.extend(CHANNEL_SORT_FIELDS);
        assert_eq!(sort_field_options(SortTarget::Channel, ItemField::Genre), expected);
    }

    #[test]
    fn target_change_resets_only_the_group_field() {
        assert_eq!(field_after_target_change(ItemField::Title, SortTarget::Group), ItemField::Group);
        assert_eq!(field_after_target_change(ItemField::Group, SortTarget::Channel), ItemField::Title);
        assert_eq!(field_after_target_change(ItemField::Name, SortTarget::Channel), ItemField::Name);
    }

    #[test]
    fn a_target_round_trip_keeps_the_field_it_showed_last() {
        let original = rule(SortTarget::Channel, ItemField::Name, None);
        let (field, touched) = field_after_target_selection(original.field, SortTarget::Group, false);
        assert_eq!((field, touched), (ItemField::Group, true));
        let (field, touched) = field_after_target_selection(field, SortTarget::Channel, touched);
        assert_eq!((field, touched), (ItemField::Title, true));
        let saved = saved_rule(
            Some(&original),
            SortTarget::Channel,
            field,
            touched,
            SortOrder::Asc,
            false,
            original.filter.clone(),
            &[],
            false,
        );
        assert_eq!(saved.field, ItemField::Title);

        // Reselecting the same target touches nothing: the saved field survives.
        let (field, touched) = field_after_target_selection(ItemField::Name, SortTarget::Channel, false);
        assert_eq!((field, touched), (ItemField::Name, false));
        let saved = saved_rule(
            Some(&original),
            SortTarget::Channel,
            field,
            touched,
            SortOrder::Asc,
            false,
            original.filter.clone(),
            &[],
            false,
        );
        assert_eq!(saved.field, ItemField::Name);
    }

    #[test]
    fn untouched_dialog_keeps_saved_field_and_sequence_shape() {
        let original = rule(SortTarget::Group, ItemField::Title, Some(Vec::new()));
        let saved = saved_rule(
            Some(&original),
            SortTarget::Group,
            ItemField::Group,
            false,
            SortOrder::Asc,
            false,
            original.filter.clone(),
            &[],
            false,
        );
        assert_eq!(saved.field, ItemField::Title);
        assert_eq!(saved.sequence, Some(Vec::new()));

        let no_sequence = rule(SortTarget::Channel, ItemField::Name, None);
        let saved = saved_rule(
            Some(&no_sequence),
            SortTarget::Channel,
            ItemField::Name,
            false,
            SortOrder::Desc,
            true,
            no_sequence.filter.clone(),
            &[],
            false,
        );
        assert_eq!(saved.sequence, None);
    }

    #[test]
    fn touched_dialog_writes_the_shown_field_and_sequence() {
        let original = rule(SortTarget::Channel, ItemField::Title, Some(vec!["^DE".to_string()]));
        let switched = saved_rule(
            Some(&original),
            SortTarget::Group,
            ItemField::Group,
            false,
            SortOrder::Asc,
            false,
            original.filter.clone(),
            &["^DE".to_string()],
            false,
        );
        assert_eq!(switched.field, ItemField::Group);
        assert_eq!(switched.sequence, Some(vec!["^DE".to_string()]));

        // The dialog shows the title for the new channel rule; the group would give every channel the same key.
        let group = rule(SortTarget::Group, ItemField::Group, None);
        let to_channel = saved_rule(
            Some(&group),
            SortTarget::Channel,
            ItemField::Title,
            false,
            SortOrder::Asc,
            false,
            group.filter.clone(),
            &[],
            false,
        );
        assert_eq!(to_channel.field, ItemField::Title);

        let retouched = saved_rule(
            Some(&original),
            SortTarget::Channel,
            ItemField::Caption,
            true,
            SortOrder::Asc,
            false,
            original.filter.clone(),
            &[],
            true,
        );
        assert_eq!(retouched.field, ItemField::Caption);
        assert_eq!(retouched.sequence, None);

        let fresh = saved_rule(
            None,
            SortTarget::Channel,
            ItemField::Title,
            false,
            SortOrder::Asc,
            false,
            "Group ~ \".*\"".to_string(),
            &["^US".to_string()],
            true,
        );
        assert_eq!(fresh.sequence, Some(vec!["^US".to_string()]));
    }

    #[test]
    fn upsert_replaces_the_edited_rule_and_appends_new_ones() {
        let mut rules = vec![rule(SortTarget::Channel, ItemField::Title, None)];
        upsert_rule(&mut rules, None, rule(SortTarget::Group, ItemField::Group, None));
        assert_eq!(rules.len(), 2);
        upsert_rule(&mut rules, Some(0), rule(SortTarget::Channel, ItemField::Name, None));
        assert_eq!(rules[0].field, ItemField::Name);
        upsert_rule(&mut rules, Some(9), rule(SortTarget::Channel, ItemField::Url, None));
        assert_eq!(rules.len(), 2);
    }
}
