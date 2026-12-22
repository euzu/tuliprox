//! Member selector (rule) table for manual groups and read-only auto order rules.

use super::draft::DraftOp;
use crate::{
    app::components::{
        define_table_columns, make_translated_header_callback, selection_first, DropDownIconButton, DropDownOption,
        DropDownSelection, Table, TableDefinition, TextButton,
    },
    i18n::{use_translation, YewI18n},
};
use shared::model::{FailoverGroupDto, MemberSelectorDto, SelectorReportDto, SelectorStatus};
use std::rc::Rc;
use yew::prelude::*;

const NO_VALUE: &str = "\u{2014}";

define_table_columns! {
    enum RuleColumn {
        Actions => ("actions", "LABEL.FAILOVER_GROUPS_COL_ACTIONS") {
            can_hide: false,
            content: false,
        },
        Kind => ("kind", "LABEL.FAILOVER_GROUPS_COL_RULE_KIND") { can_hide: false },
        Value => ("value", "LABEL.FAILOVER_GROUPS_COL_RULE_VALUE") { can_hide: false },
        Input => ("input", "LABEL.FAILOVER_GROUPS_COL_INPUT"),
        Status => ("status", "LABEL.FAILOVER_GROUPS_COL_CIRCUIT") { can_hide: false },
    }
}

/// Criteria kind supported by the rule editor and selector table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectorKind {
    StreamId,
    Name,
    Title,
    NameRegex,
    Group,
    EpgChannelId,
}

impl SelectorKind {
    pub const ALL: [Self; 6] =
        [Self::StreamId, Self::Name, Self::Title, Self::NameRegex, Self::Group, Self::EpgChannelId];

    pub const fn id(self) -> &'static str {
        match self {
            Self::StreamId => "stream_id",
            Self::Name => "name",
            Self::Title => "title",
            Self::NameRegex => "name_regex",
            Self::Group => "group",
            Self::EpgChannelId => "epg_channel_id",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> { Self::ALL.into_iter().find(|kind| kind.id() == id) }

    pub const fn label_key(self) -> &'static str {
        match self {
            Self::StreamId => "LABEL.FAILOVER_GROUPS_RULE_KIND_STREAM_ID",
            Self::Name => "LABEL.FAILOVER_GROUPS_RULE_KIND_NAME",
            Self::Title => "LABEL.FAILOVER_GROUPS_RULE_KIND_TITLE",
            Self::NameRegex => "LABEL.FAILOVER_GROUPS_RULE_KIND_NAME_REGEX",
            Self::Group => "LABEL.FAILOVER_GROUPS_RULE_KIND_GROUP",
            Self::EpgChannelId => "LABEL.FAILOVER_GROUPS_RULE_KIND_EPG_ID",
        }
    }
}

/// Every non-`input` criterion present on `selector`, in display order.
pub fn selector_criteria(selector: &MemberSelectorDto) -> Vec<(SelectorKind, &str)> {
    let mut criteria = Vec::new();
    if let Some(val) = selector.stream_id.as_deref().filter(|s| !s.is_empty()) {
        criteria.push((SelectorKind::StreamId, val));
    }
    if let Some(val) = selector.name.as_deref().filter(|s| !s.is_empty()) {
        criteria.push((SelectorKind::Name, val));
    }
    if let Some(val) = selector.title.as_deref().filter(|s| !s.is_empty()) {
        criteria.push((SelectorKind::Title, val));
    }
    if let Some(val) = selector.name_regex.as_deref().filter(|s| !s.trim().is_empty()) {
        criteria.push((SelectorKind::NameRegex, val));
    }
    if let Some(val) = selector.group.as_deref().filter(|s| !s.is_empty()) {
        criteria.push((SelectorKind::Group, val));
    }
    if let Some(val) = selector.epg_channel_id.as_deref().filter(|s| !s.is_empty()) {
        criteria.push((SelectorKind::EpgChannelId, val));
    }
    criteria
}

/// Whether `selector` can be edited in the single-criterion rule dialog.
pub fn rule_editable(selector: &MemberSelectorDto) -> bool { selector_criteria(selector).len() <= 1 }

/// Builds a `MemberSelectorDto` from a single kind, input and value.
pub fn build_selector(kind: SelectorKind, input: &str, value: &str) -> MemberSelectorDto {
    let input = input.trim().to_string();
    let val = if kind == SelectorKind::NameRegex { value.to_string() } else { value.trim().to_string() };
    let mut selector = MemberSelectorDto { input, ..Default::default() };
    match kind {
        SelectorKind::StreamId => selector.stream_id = Some(val),
        SelectorKind::Name => selector.name = Some(val),
        SelectorKind::Title => selector.title = Some(val),
        SelectorKind::NameRegex => selector.name_regex = Some(val),
        SelectorKind::Group => selector.group = Some(val),
        SelectorKind::EpgChannelId => selector.epg_channel_id = Some(val),
    }
    selector
}

/// Formats `(kind, value, input)` cells for `selector`.
pub fn format_selector_cells(selector: &MemberSelectorDto, translate: &YewI18n) -> (String, String, String) {
    let input = if selector.input.trim().is_empty() { NO_VALUE.to_string() } else { selector.input.trim().to_string() };
    let criteria = selector_criteria(selector);
    match criteria.as_slice() {
        [] if !selector.input.trim().is_empty() => {
            (translate.t("LABEL.FAILOVER_GROUPS_COL_INPUT"), NO_VALUE.to_string(), input)
        }
        [] => (NO_VALUE.to_string(), NO_VALUE.to_string(), NO_VALUE.to_string()),
        [(kind, val)] => (translate.t(kind.label_key()), (*val).to_string(), input),
        many => {
            let kinds = many.iter().map(|(kind, _)| translate.t(kind.label_key())).collect::<Vec<_>>().join(", ");
            let values = many
                .iter()
                .map(|(kind, val)| format!("{}: {val}", translate.t(kind.label_key())))
                .collect::<Vec<_>>()
                .join(", ");
            (kinds, values, input)
        }
    }
}

/// Compact one-line description of a selector for diagnostics listings.
pub fn format_selector_summary(selector: &MemberSelectorDto, translate: &YewI18n) -> String {
    let (kind, value, input) = format_selector_cells(selector, translate);
    if input == NO_VALUE {
        format!("{kind}: {value}")
    } else if value == NO_VALUE {
        format!("{kind}: {input}")
    } else {
        format!("{kind}: {value} ({input})")
    }
}

/// Resolution status of one selector rule against the current preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleStatus {
    Resolved(usize),
    Unresolved,
    Ambiguous(usize),
}

/// Pure status mapping for one selector rule:
/// - Static selectors are `Resolved(1)` if their ref appears in `group_dto.members`, else `Unresolved`.
/// - Dynamic selectors look up `(manual, group_key, index)` in `reports`.
///
/// Returns `None` when no preview is available yet or when a dynamic selector has no report for this index.
pub fn rule_status(
    preview: Option<(&[SelectorReportDto], Option<&FailoverGroupDto>)>,
    manual: bool,
    group_key: &str,
    index: usize,
    selector: &MemberSelectorDto,
) -> Option<RuleStatus> {
    let (reports, group_dto) = preview?;
    if let Some(static_ref) = selector.as_static_ref() {
        let resolved = group_dto.is_some_and(|dto| dto.members.iter().any(|m| m.member_ref == static_ref));
        return Some(if resolved { RuleStatus::Resolved(1) } else { RuleStatus::Unresolved });
    }
    let report = reports.iter().find(|r| r.manual == manual && r.group == group_key && r.index == index)?;
    Some(match report.status {
        SelectorStatus::Resolved => RuleStatus::Resolved(report.matched.len()),
        SelectorStatus::Unresolved => RuleStatus::Unresolved,
        SelectorStatus::Ambiguous => RuleStatus::Ambiguous(report.matched.len()),
    })
}

pub fn format_rule_status(status: Option<RuleStatus>, translate: &YewI18n) -> String {
    match status {
        Some(RuleStatus::Resolved(count)) => {
            translate.t("LABEL.FAILOVER_GROUPS_RULE_STATUS_RESOLVED").replace("{count}", &count.to_string())
        }
        Some(RuleStatus::Unresolved) => translate.t("LABEL.FAILOVER_GROUPS_RULE_STATUS_UNRESOLVED"),
        Some(RuleStatus::Ambiguous(count)) => {
            translate.t("LABEL.FAILOVER_GROUPS_RULE_STATUS_AMBIGUOUS").replace("{count}", &count.to_string())
        }
        None => NO_VALUE.to_string(),
    }
}

const fn rule_status_class(status: Option<RuleStatus>) -> &'static str {
    match status {
        Some(RuleStatus::Resolved(_)) => "tp__failover-groups__rule-status--ok",
        Some(RuleStatus::Ambiguous(_)) => "tp__failover-groups__rule-status--warn",
        Some(RuleStatus::Unresolved) => "tp__failover-groups__rule-status--error",
        None => "",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleAction {
    Edit,
    Up,
    Down,
    First,
    Last,
    Remove,
}

/// Converts a non-dialog rule action at `index` into a `DraftOp`.
pub fn rule_action_op(group_id: &str, len: usize, index: usize, action: RuleAction) -> Option<DraftOp> {
    if index >= len {
        return None;
    }
    match action {
        RuleAction::Edit => None,
        RuleAction::Up => {
            let to = index.checked_sub(1)?;
            Some(DraftOp::ReorderSelectors { group: group_id.to_string(), from: index, to })
        }
        RuleAction::Down => {
            let to = index + 1;
            (to < len).then(|| DraftOp::ReorderSelectors { group: group_id.to_string(), from: index, to })
        }
        RuleAction::First => {
            (index > 0).then(|| DraftOp::ReorderSelectors { group: group_id.to_string(), from: index, to: 0 })
        }
        RuleAction::Last => (index + 1 < len).then(|| DraftOp::ReorderSelectors {
            group: group_id.to_string(),
            from: index,
            to: len - 1,
        }),
        RuleAction::Remove => Some(DraftOp::RemoveSelector { group: group_id.to_string(), index }),
    }
}

#[derive(Debug, Clone, PartialEq)]
struct RuleRow {
    index: usize,
    selector: MemberSelectorDto,
    status: Option<RuleStatus>,
}

#[derive(Properties, PartialEq)]
pub struct SelectorTableProps {
    pub group_key: String,
    pub manual: bool,
    pub selectors: Rc<Vec<MemberSelectorDto>>,
    pub group_dto: Option<Rc<FailoverGroupDto>>,
    pub selector_reports: Option<Rc<Vec<SelectorReportDto>>>,
    pub read_only: bool,
    pub on_op: Callback<DraftOp>,
    pub on_add: Callback<()>,
    pub on_edit: Callback<(usize, MemberSelectorDto)>,
}

#[component]
pub fn SelectorTable(props: &SelectorTableProps) -> Html {
    let translate = use_translation();
    let columns = use_memo((), |()| RuleColumn::columns());

    let rows: Rc<Vec<Rc<RuleRow>>> = use_memo(
        (
            props.selectors.clone(),
            props.group_dto.clone(),
            props.selector_reports.clone(),
            props.manual,
            props.group_key.clone(),
        ),
        |(selectors, group_dto, reports, manual, group_key)| {
            let preview = reports.as_deref().map(|r| (r.as_slice(), group_dto.as_deref()));
            selectors
                .iter()
                .enumerate()
                .map(|(index, selector)| {
                    Rc::new(RuleRow {
                        index,
                        selector: selector.clone(),
                        status: rule_status(preview, *manual, group_key, index, selector),
                    })
                })
                .collect()
        },
    );

    let on_action = {
        let group_key = props.group_key.clone();
        let selectors = props.selectors.clone();
        let on_op = props.on_op.clone();
        let on_edit = props.on_edit.clone();
        Callback::from(move |(index, action): (usize, RuleAction)| {
            if action == RuleAction::Edit {
                if let Some(sel) = selectors.get(index).filter(|sel| rule_editable(sel)) {
                    on_edit.emit((index, sel.clone()));
                }
                return;
            }
            if let Some(op) = rule_action_op(&group_key, selectors.len(), index, action) {
                on_op.emit(op);
            }
        })
    };

    let render_header_cell = make_translated_header_callback(translate.clone(), |index| {
        RuleColumn::from_index(index).map(RuleColumn::header_label)
    });

    let definition = {
        let columns = columns.clone();
        let translate = translate.clone();
        let read_only = props.read_only;
        let total = props.selectors.len();
        use_memo((rows.clone(), read_only, total, on_action.clone()), move |(rows, read_only, total, on_action)| {
            let read_only = *read_only;
            let total = *total;
            let render_data_cell = {
                let on_action = on_action.clone();
                let translate = translate.clone();
                Callback::<(usize, usize, Rc<RuleRow>), Html>::from(
                    move |(_, col, row): (usize, usize, Rc<RuleRow>)| {
                        let index = row.index;
                        let (kind, value, input) = format_selector_cells(&row.selector, &translate);
                        match RuleColumn::from_index(col) {
                            Some(RuleColumn::Actions) if !read_only => {
                                let mut opts = Vec::new();
                                if rule_editable(&row.selector) {
                                    opts.push(DropDownOption::new("edit", html! { translate.t("LABEL.EDIT") }, false));
                                }
                                if index > 0 {
                                    opts.push(DropDownOption::new(
                                        "up",
                                        html! { translate.t("LABEL.FAILOVER_GROUPS_MOVE_UP") },
                                        false,
                                    ));
                                }
                                if index + 1 < total {
                                    opts.push(DropDownOption::new(
                                        "down",
                                        html! { translate.t("LABEL.FAILOVER_GROUPS_MOVE_DOWN") },
                                        false,
                                    ));
                                }
                                if index > 0 {
                                    opts.push(DropDownOption::new(
                                        "first",
                                        html! { translate.t("LABEL.FAILOVER_GROUPS_MOVE_FIRST") },
                                        false,
                                    ));
                                }
                                if index + 1 < total {
                                    opts.push(DropDownOption::new(
                                        "last",
                                        html! { translate.t("LABEL.FAILOVER_GROUPS_MOVE_LAST") },
                                        false,
                                    ));
                                }
                                opts.push(DropDownOption::new(
                                    "remove",
                                    html! { translate.t("LABEL.FAILOVER_GROUPS_REMOVE_RULE") },
                                    false,
                                ));
                                let options = Rc::new(opts);
                                let on_select = {
                                    let on_action = on_action.clone();
                                    Callback::from(move |(_, selection): (String, DropDownSelection)| {
                                        let action = match selection_first(&selection) {
                                            Some("edit") => RuleAction::Edit,
                                            Some("up") => RuleAction::Up,
                                            Some("down") => RuleAction::Down,
                                            Some("first") => RuleAction::First,
                                            Some("last") => RuleAction::Last,
                                            Some("remove") => RuleAction::Remove,
                                            _ => return,
                                        };
                                        on_action.emit((index, action));
                                    })
                                };
                                html! {
                                    <DropDownIconButton name={format!("rule-actions-{index}")} icon="Popup"
                                        aria_label={Some(translate.t("LABEL.FAILOVER_GROUPS_COL_ACTIONS"))}
                                        options={options} on_select={on_select}/>
                                }
                            }
                            Some(RuleColumn::Kind) => html! { kind },
                            Some(RuleColumn::Value) => html! { value },
                            Some(RuleColumn::Input) => html! { input },
                            Some(RuleColumn::Status) => {
                                let text = format_rule_status(row.status, &translate);
                                let class = classes!("tp__failover-groups__rule-status", rule_status_class(row.status));
                                html! { <span {class}>{ text }</span> }
                            }
                            _ => html! {},
                        }
                    },
                )
            };
            Rc::new(TableDefinition::<RuleRow> {
                table_id: "failover_groups.rules".into(),
                columns: columns.clone(),
                row_key: Callback::from(|(_, row): (usize, Rc<RuleRow>)| format!("rule-{}", row.index).into()),
                items: if rows.is_empty() { None } else { Some(rows.clone()) },
                on_sort: Callback::noop(),
                render_header_cell: render_header_cell.clone(),
                render_data_cell,
            })
        })
    };

    let heading_key =
        if props.manual { "LABEL.FAILOVER_GROUPS_MEMBER_RULES" } else { "LABEL.FAILOVER_GROUPS_ORDER_RULES" };
    let on_add = {
        let on_add = props.on_add.clone();
        Callback::from(move |_: String| on_add.emit(()))
    };

    html! {
        <div class="tp__failover-groups__rules">
            <div class="tp__failover-groups__rules-header">
                <h4>{ translate.t(heading_key) }</h4>
                if props.manual && !props.read_only {
                    <TextButton name="add_rule" icon="Add" class="tertiary"
                        title={translate.t("LABEL.FAILOVER_GROUPS_ADD_RULE")} onclick={on_add}/>
                }
            </div>
            <Table<RuleRow> definition={(*definition).clone()} />
        </div>
    }
}
