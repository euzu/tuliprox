//! Editor for a target's `rename` rules and mapping id list.
//!
//! Rules run one after another in list order. The backend applies each
//! rule as a regex replace on the current field value and writes it
//! back only when the field setter accepts it, so new rules offer the
//! writable fields from `shared` while existing rules for other
//! fields stay visible and editable.

use crate::{
    app::components::{
        define_table_columns, input::Input, make_translated_header_callback, selection_first, ContentDialog,
        DropDownOption, DropDownSelection, IconButton, Select, Table, TableDefinition, TextButton,
    },
    config_field_child,
    i18n::use_translation,
    model::{DialogAction, DialogActions, DialogResult},
};
use shared::model::{
    apply_rename_rules, rename_field_writable, validate_rename_pattern, ConfigRenameDto, ItemField, PatternTemplate,
    RENAME_WRITABLE_FIELDS,
};
use std::{rc::Rc, str::FromStr};
use web_sys::window;
use yew::{create_portal, prelude::*};

define_table_columns! {
    enum RenameColumn {
        Actions => ("actions", "TABLE_COLUMNS.ACTIONS") {
            can_hide: false,
            content: false,
            header_label: Some("LABEL.EMPTY"),
        },
        Field => ("field", "LABEL.FIELD") { can_hide: false },
        Pattern => ("pattern", "LABEL.PATTERN") { can_hide: false },
        NewName => ("new_name", "LABEL.NEW_NAME") { can_hide: false },
    }
}

/// Move the item at `index` one step towards the front. A no-op at 0.
pub fn move_up<T>(items: &mut [T], index: usize) {
    if index > 0 && index < items.len() {
        items.swap(index, index - 1);
    }
}

/// Move the item at `index` one step towards the back. A no-op at the last index.
pub fn move_down<T>(items: &mut [T], index: usize) {
    if index + 1 < items.len() {
        items.swap(index, index + 1);
    }
}

/// Remove the item at `index`. A no-op when `index` is out of range.
pub fn delete_at<T>(items: &mut Vec<T>, index: usize) {
    if index < items.len() {
        items.remove(index);
    }
}

/// Save shape of a list field: an empty list is stored as `None`.
pub fn list_to_option<T>(items: Vec<T>) -> Option<Vec<T>> { (!items.is_empty()).then_some(items) }

/// Why a rename pattern cannot be applied.
#[derive(Debug, Clone, PartialEq)]
pub enum RenamePatternError {
    Empty,
    Invalid(String),
}

/// The error for a pattern typed in the editor, with templates resolved
/// by the same shared code the backend prepare uses. An unknown
/// `!NAME!` placeholder stays literal there, so it is not an error.
pub fn rename_pattern_error(pattern: &str, templates: Option<&[PatternTemplate]>) -> Option<RenamePatternError> {
    if pattern.is_empty() {
        return Some(RenamePatternError::Empty);
    }
    validate_rename_pattern(pattern, templates).err().map(|err| RenamePatternError::Invalid(err.to_string()))
}

/// The sample text after every rule for `field`, in list order.
///
/// A field the rename setter refuses keeps its text, as in the backend.
pub fn rename_sample(
    rules: &[ConfigRenameDto],
    templates: Option<&[PatternTemplate]>,
    field: ItemField,
    value: &str,
) -> Result<String, RenamePatternError> {
    if !rename_field_writable(field) {
        return Ok(value.to_string());
    }
    apply_rename_rules(rules, templates, field, value).map_err(|err| RenamePatternError::Invalid(err.to_string()))
}

/// Append a mapping id unless it is already chosen.
///
/// Ids that no longer exist in the config stay in the list: this only
/// ever adds, it never filters the current selection by availability.
pub fn add_mapping_id(ids: &mut Vec<String>, id: &str) {
    if !id.is_empty() && !ids.iter().any(|chosen| chosen == id) {
        ids.push(id.to_string());
    }
}

/// A chosen mapping id for display, marked when the config lists no
/// such mapping. Without any available mappings nothing is marked.
pub fn mapping_display_label(id: &str, available: &[String], unknown_label: &str) -> String {
    if available.is_empty() || available.iter().any(|known| known == id) {
        id.to_string()
    } else {
        format!("{id} ({unknown_label})")
    }
}

#[derive(Properties, Clone, PartialEq)]
pub struct TargetRenameEditorProps {
    pub rules: Rc<Vec<ConfigRenameDto>>,
    #[prop_or_else(Callback::noop)]
    pub on_change: Callback<Option<Vec<ConfigRenameDto>>>,
    #[prop_or(true)]
    pub readonly: bool,
    #[prop_or_default]
    pub templates: Option<Vec<PatternTemplate>>,
}

/// The field a new rule or a fresh sample starts with: the first
/// writable rule field, else `Group`.
fn default_sample_field(rules: &[ConfigRenameDto]) -> ItemField {
    rules.iter().find(|rule| rename_field_writable(rule.field)).map_or(ItemField::Group, |rule| rule.field)
}

#[component]
pub fn TargetRenameEditor(props: &TargetRenameEditorProps) -> Html {
    let translate = use_translation();
    let rules = Rc::clone(&props.rules);
    let on_change = props.on_change.clone();
    let readonly = props.readonly;
    let templates = props.templates.clone();

    let dialog_open = use_state(|| false);
    let editing = use_state(|| None::<usize>);
    let draft_field = use_state(|| ItemField::Group);
    let draft_pattern = use_state(String::new);
    let draft_new_name = use_state(String::new);
    // The rules can arrive after the first render, so the default is not stored.
    let chosen_sample_field = use_state(|| None::<ItemField>);
    let sample_field = chosen_sample_field.unwrap_or_else(|| default_sample_field(&props.rules));
    let sample_text = use_state(String::new);

    let open_add = {
        let dialog_open = dialog_open.clone();
        let editing = editing.clone();
        let draft_field = draft_field.clone();
        let draft_pattern = draft_pattern.clone();
        let draft_new_name = draft_new_name.clone();
        Callback::from(move |_: String| {
            editing.set(None);
            draft_field.set(ItemField::Group);
            draft_pattern.set(String::new());
            draft_new_name.set(String::new());
            dialog_open.set(true);
        })
    };

    let open_edit = {
        let dialog_open = dialog_open.clone();
        let editing = editing.clone();
        let draft_field = draft_field.clone();
        let draft_pattern = draft_pattern.clone();
        let draft_new_name = draft_new_name.clone();
        let rules = Rc::clone(&rules);
        Callback::from(move |index: usize| {
            if let Some(rule) = rules.get(index) {
                editing.set(Some(index));
                draft_field.set(rule.field);
                draft_pattern.set(rule.pattern.clone());
                draft_new_name.set(rule.new_name.clone());
                dialog_open.set(true);
            }
        })
    };

    let pattern_error = rename_pattern_error(&draft_pattern, templates.as_deref());
    let pattern_error_text = pattern_error.as_ref().map(|error| match error {
        RenamePatternError::Empty => translate.t("LABEL.RENAME_PATTERN_EMPTY"),
        RenamePatternError::Invalid(detail) => format!("{} {detail}", translate.t("LABEL.RENAME_PATTERN_INVALID")),
    });

    let handle_dialog_result = {
        let dialog_open = dialog_open.clone();
        let editing = editing.clone();
        let draft_field = draft_field.clone();
        let draft_pattern = draft_pattern.clone();
        let draft_new_name = draft_new_name.clone();
        let rules = Rc::clone(&rules);
        let templates = templates.clone();
        let on_change = on_change.clone();
        Callback::from(move |result: DialogResult| {
            if result != DialogResult::Ok {
                dialog_open.set(false);
                return;
            }
            if rename_pattern_error(&draft_pattern, templates.as_deref()).is_some() {
                return;
            }
            let rule = ConfigRenameDto {
                field: *draft_field,
                pattern: (*draft_pattern).clone(),
                new_name: (*draft_new_name).clone(),
                t_pattern: None,
            };
            let mut updated = (*rules).clone();
            match *editing {
                Some(index) => {
                    if let Some(edited) = updated.get_mut(index) {
                        *edited = rule;
                    }
                }
                None => updated.push(rule),
            }
            on_change.emit(list_to_option(updated));
            dialog_open.set(false);
        })
    };

    let field_options_for = |current: ItemField| {
        let mut fields = RENAME_WRITABLE_FIELDS.to_vec();
        if !fields.contains(&current) {
            fields.insert(0, current);
        }
        Rc::new(
            fields
                .iter()
                .map(|field| DropDownOption::new(field.as_ref(), html! { field.to_string() }, *field == current))
                .collect::<Vec<_>>(),
        )
    };

    let on_draft_field_select = {
        let draft_field = draft_field.clone();
        Callback::from(move |(_name, selection): (String, DropDownSelection)| {
            if let Some(value) = selection_first(&selection) {
                if let Ok(field) = ItemField::from_str(value) {
                    draft_field.set(field);
                }
            }
        })
    };

    let on_sample_field_select = {
        let chosen_sample_field = chosen_sample_field.clone();
        Callback::from(move |(_name, selection): (String, DropDownSelection)| {
            if let Some(value) = selection_first(&selection) {
                if let Ok(field) = ItemField::from_str(value) {
                    chosen_sample_field.set(Some(field));
                }
            }
        })
    };

    let on_sample_text_change = {
        let sample_text = sample_text.clone();
        Callback::from(move |value: String| sample_text.set(value))
    };

    let sample_result = use_memo(
        (Rc::clone(&rules), templates.clone(), sample_field, (*sample_text).clone()),
        |(rules, templates, field, text)| rename_sample(rules, templates.as_deref(), *field, text),
    );

    let render_data_cell = {
        let translator = translate.clone();
        let on_change = on_change.clone();
        let rules = Rc::clone(&rules);
        let open_edit = open_edit.clone();
        let rule_count = rules.len();
        Callback::<(usize, usize, Rc<ConfigRenameDto>), Html>::from(
            move |(row, col, item): (usize, usize, Rc<ConfigRenameDto>)| match RenameColumn::from_index(col) {
                Some(RenameColumn::Actions) => {
                    if readonly {
                        html! {}
                    } else {
                        let move_up_cb = {
                            let rules = Rc::clone(&rules);
                            let on_change = on_change.clone();
                            Callback::from(move |(_name, _event): (String, MouseEvent)| {
                                let mut updated = (*rules).clone();
                                move_up(&mut updated, row);
                                on_change.emit(list_to_option(updated));
                            })
                        };
                        let move_down_cb = {
                            let rules = Rc::clone(&rules);
                            let on_change = on_change.clone();
                            Callback::from(move |(_name, _event): (String, MouseEvent)| {
                                let mut updated = (*rules).clone();
                                move_down(&mut updated, row);
                                on_change.emit(list_to_option(updated));
                            })
                        };
                        let delete_cb = {
                            let rules = Rc::clone(&rules);
                            let on_change = on_change.clone();
                            Callback::from(move |(_name, _event): (String, MouseEvent)| {
                                let mut updated = (*rules).clone();
                                delete_at(&mut updated, row);
                                on_change.emit(list_to_option(updated));
                            })
                        };
                        let edit_cb = {
                            let open_edit = open_edit.clone();
                            Callback::from(move |(_name, _event): (String, MouseEvent)| open_edit.emit(row))
                        };
                        html! {
                            <div class="tp__target-rename-editor__actions">
                                <IconButton name={format!("edit-rename-{row}")} icon="Edit"
                                    hint={translator.t("LABEL.EDIT")} onclick={edit_cb} />
                                <IconButton name={format!("move-up-rename-{row}")} icon="ArrowUp"
                                    hint={translator.t("LABEL.MOVE_UP")} aria_disabled={row == 0}
                                    onclick={move_up_cb} />
                                <IconButton name={format!("move-down-rename-{row}")} icon="ArrowDown"
                                    hint={translator.t("LABEL.MOVE_DOWN")} aria_disabled={row + 1 >= rule_count}
                                    onclick={move_down_cb} />
                                <IconButton name={format!("delete-rename-{row}")} icon="Delete"
                                    hint={translator.t("LABEL.DELETE")} onclick={delete_cb} />
                            </div>
                        }
                    }
                }
                Some(RenameColumn::Field) => html! { item.field.to_string() },
                Some(RenameColumn::Pattern) => html! { item.pattern.clone() },
                Some(RenameColumn::NewName) => html! { item.new_name.clone() },
                None => html! {},
            },
        )
    };

    let table_definition = {
        let items =
            if rules.is_empty() { None } else { Some(Rc::new(rules.iter().cloned().map(Rc::new).collect::<Vec<_>>())) };
        Rc::new(TableDefinition::<ConfigRenameDto> {
            table_id: "target.rename_rules".into(),
            columns: Rc::new(RenameColumn::columns()),
            row_key: Callback::from(|(index, _item): (usize, Rc<ConfigRenameDto>)| index.to_string().into()),
            items,
            on_sort: Callback::noop(),
            render_header_cell: make_translated_header_callback(translate.clone(), |index| {
                RenameColumn::from_index(index).map(RenameColumn::header_label)
            }),
            render_data_cell,
        })
    };

    let sample_result_view = match &*sample_result {
        Ok(value) => html! { <span class="tp__form-field__value">{ value.clone() }</span> },
        Err(RenamePatternError::Empty) => {
            html! { <span class="tp__target-rename-editor__error">{ translate.t("LABEL.RENAME_PATTERN_EMPTY") }</span> }
        }
        Err(RenamePatternError::Invalid(detail)) => {
            html! { <span class="tp__target-rename-editor__error">{ format!("{} {detail}", translate.t("LABEL.RENAME_PATTERN_INVALID")) }</span> }
        }
    };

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
        .with_disabled(pattern_error.is_some())],
    };

    let dialog_title = if editing.is_some() { "LABEL.EDIT_RENAME_RULE" } else { "LABEL.ADD_RENAME_RULE" };
    let on_pattern_change = {
        let draft_pattern = draft_pattern.clone();
        Callback::from(move |value: String| draft_pattern.set(value))
    };
    let on_new_name_change = {
        let draft_new_name = draft_new_name.clone();
        Callback::from(move |value: String| draft_new_name.set(value))
    };

    html! {
        <div class="tp__target-rename-editor">
            if !readonly {
                <div class="tp__target-rename-editor__toolbar">
                    <TextButton name="add_rename_rule" icon="Add" class="primary"
                        title={translate.t("LABEL.ADD_RENAME_RULE")} onclick={open_add} />
                </div>
            }
            <Table<ConfigRenameDto> definition={table_definition} />
            if !readonly {
                <div class="tp__target-rename-editor__sample">
                    { config_field_child!(translate.t("LABEL.FIELD"), "TARGET_FORM.RENAME_SAMPLE_FIELD", "TARGET_FORM.RENAME_FIELD", {
                        html! {
                            <Select
                                name={"rename_sample_field"}
                                multi_select={false}
                                options={field_options_for(sample_field)}
                                on_select={on_sample_field_select}
                            />
                        }
                    }) }
                    <Input
                        label={Some(translate.t("LABEL.SAMPLE_TEXT"))}
                        name={"rename_sample_text".to_string()}
                        value={(*sample_text).clone()}
                        hint_key={Some("TARGET_FORM.RENAME_SAMPLE_TEXT".to_string())}
                        on_change={Some(on_sample_text_change)}
                    />
                    { config_field_child!(translate.t("LABEL.SAMPLE_RESULT"), "TARGET_FORM.RENAME_SAMPLE_RESULT", "TARGET_FORM.RENAME_SAMPLE_TEXT", {
                        sample_result_view
                    }) }
                </div>
            }
            if *dialog_open && !readonly {
                {{
                    let dialog = html! {
                        <ContentDialog
                            content={html! {
                                <div class="tp__target-rename-editor__dialog">
                                    <h2>{ translate.t(dialog_title) }</h2>
                                    { config_field_child!(translate.t("LABEL.FIELD"), "TARGET_FORM.RENAME_FIELD", "TARGET_FORM.RENAME_FIELD", {
                                        html! {
                                            <Select
                                                name={"rename_field"}
                                                multi_select={false}
                                                options={field_options_for(*draft_field)}
                                                on_select={on_draft_field_select}
                                            />
                                        }
                                    }) }
                                    <Input
                                        label={Some(translate.t("LABEL.PATTERN"))}
                                        name={"rename_pattern".to_string()}
                                        value={(*draft_pattern).clone()}
                                        hint_key={Some("TARGET_FORM.RENAME_PATTERN".to_string())}
                                        error={pattern_error_text.clone()}
                                        on_change={Some(on_pattern_change)}
                                    />
                                    <Input
                                        label={Some(translate.t("LABEL.NEW_NAME"))}
                                        name={"rename_new_name".to_string()}
                                        value={(*draft_new_name).clone()}
                                        hint_key={Some("TARGET_FORM.RENAME_NEW_NAME".to_string())}
                                        on_change={Some(on_new_name_change)}
                                    />
                                </div>
                            }}
                            actions={dialog_actions}
                            close_on_backdrop_click={false}
                            close_on_confirm={false}
                            on_confirm={handle_dialog_result}
                        />
                    };
                    // Keep the overlay outside scrolling forms so WebKit cannot clip it.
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
        add_mapping_id, default_sample_field, delete_at, list_to_option, mapping_display_label, move_down, move_up,
        rename_pattern_error, rename_sample, RenamePatternError,
    };
    use shared::model::{ConfigRenameDto, ItemField, PatternTemplate, TemplateValue};

    fn rule(field: ItemField, pattern: &str, new_name: &str) -> ConfigRenameDto {
        ConfigRenameDto { field, pattern: pattern.to_string(), new_name: new_name.to_string(), t_pattern: None }
    }

    fn three_rules() -> Vec<ConfigRenameDto> {
        vec![
            rule(ItemField::Group, "^DE", "1. DE"),
            rule(ItemField::Name, "Sports", "News"),
            rule(ItemField::Group, "DE", "XX"),
        ]
    }

    #[test]
    fn move_up_at_first_rule_is_noop_and_in_middle_swaps() {
        let mut rules = three_rules();
        move_up(&mut rules, 0);
        assert_eq!(rules[0].pattern, "^DE");
        move_up(&mut rules, 2);
        assert_eq!(rules[1].pattern, "DE");
        assert_eq!(rules[2].pattern, "Sports");
        move_up(&mut rules, 9);
        assert_eq!(rules.len(), 3);
    }

    #[test]
    fn move_down_at_last_rule_is_noop_and_in_middle_swaps() {
        let mut rules = three_rules();
        move_down(&mut rules, 2);
        assert_eq!(rules[2].pattern, "DE");
        move_down(&mut rules, 0);
        assert_eq!(rules[0].pattern, "Sports");
        assert_eq!(rules[1].pattern, "^DE");
        move_down(&mut rules, 9);
        assert_eq!(rules.len(), 3);
    }

    #[test]
    fn delete_removes_exactly_the_indexed_rule() {
        let mut rules = three_rules();
        delete_at(&mut rules, 1);
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[1].pattern, "DE");
        delete_at(&mut rules, 5);
        assert_eq!(rules.len(), 2);
        delete_at(&mut rules, 1);
        delete_at(&mut rules, 0);
        assert_eq!(rules.len(), 0);
    }

    #[test]
    fn empty_rule_list_becomes_none() {
        assert_eq!(list_to_option(Vec::<ConfigRenameDto>::new()), None);
        let rules = three_rules();
        assert_eq!(list_to_option(rules.clone()), Some(rules));
        assert_eq!(list_to_option(Vec::<String>::new()), None);
    }

    #[test]
    fn pattern_error_reports_empty_and_invalid_only() {
        assert_eq!(rename_pattern_error("", None), Some(RenamePatternError::Empty));
        assert!(matches!(rename_pattern_error("^(", None), Some(RenamePatternError::Invalid(_))));
        assert_eq!(rename_pattern_error("^US", None), None);
        assert_eq!(rename_pattern_error("!NOPE!", None), None);
    }

    #[test]
    fn pattern_error_resolves_templates() {
        let templates = vec![PatternTemplate {
            name: "GROUP_PATTERN".to_string(),
            value: TemplateValue::Single("^US".to_string()),
            placeholder: "!GROUP_PATTERN!".to_string(),
        }];
        assert_eq!(rename_pattern_error("!GROUP_PATTERN! (.*)", Some(&templates)), None);
        let broken = vec![PatternTemplate {
            name: "GROUP_PATTERN".to_string(),
            value: TemplateValue::Single("^(".to_string()),
            placeholder: "!GROUP_PATTERN!".to_string(),
        }];
        assert!(matches!(rename_pattern_error("!GROUP_PATTERN!", Some(&broken)), Some(RenamePatternError::Invalid(_))));
    }

    #[test]
    fn sample_applies_several_rules_in_order_for_one_field() {
        let rules = three_rules();
        assert_eq!(rename_sample(&rules, None, ItemField::Group, "DE Sports"), Ok("1. XX Sports".to_string()));
        assert_eq!(rename_sample(&rules, None, ItemField::Name, "DE Sports"), Ok("DE News".to_string()));
    }

    #[test]
    fn sample_keeps_text_for_read_only_field_and_reports_invalid_rule() {
        let rules = vec![rule(ItemField::Year, "2020", "2021")];
        assert_eq!(rename_sample(&rules, None, ItemField::Year, "2020"), Ok("2020".to_string()));
        let broken = vec![rule(ItemField::Group, "^(", "x")];
        assert!(matches!(rename_sample(&broken, None, ItemField::Group, "DE"), Err(RenamePatternError::Invalid(_))));
        let empty = vec![rule(ItemField::Group, "", "-")];
        assert_eq!(rename_sample(&empty, None, ItemField::Group, "DE"), Ok("-D-E-".to_string()));
    }

    #[test]
    fn default_sample_field_skips_read_only_rules() {
        let rules = vec![rule(ItemField::Year, "2020", "2021"), rule(ItemField::Name, "a", "b")];
        assert_eq!(default_sample_field(&rules), ItemField::Name);
        assert_eq!(default_sample_field(&[]), ItemField::Group);
    }

    #[test]
    fn adding_mapping_keeps_unknown_id_and_skips_duplicates() {
        let mut chosen = vec!["known".to_string(), "gone".to_string(), "known".to_string()];
        add_mapping_id(&mut chosen, "other");
        add_mapping_id(&mut chosen, "known");
        add_mapping_id(&mut chosen, "");
        assert_eq!(chosen, ["known", "gone", "known", "other"]);
        assert_eq!(list_to_option(chosen.clone()), Some(chosen));
    }

    #[test]
    fn mapping_label_marks_unknown_id_only_with_available_mappings() {
        let available = vec!["known".to_string()];
        assert_eq!(mapping_display_label("known", &available, "unknown"), "known");
        assert_eq!(mapping_display_label("gone", &available, "unknown"), "gone (unknown)");
        assert_eq!(mapping_display_label("gone", &[], "unknown"), "gone");
    }
}
