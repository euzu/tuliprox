//! Member table of the selected group: order, health columns and the per-member actions.

use super::{
    candidate_panel::{holders_with_current, Membership},
    draft::{DraftOp, GroupRef},
    health::{bitrate_label, circuit_label_key, health_class, qos_label, slots_label},
};
use crate::{
    app::components::{
        define_table_columns, make_translated_header_callback, selection_first, AppIcon, DropDownIconButton,
        DropDownOption, IconButton, Table, TableDefinition,
    },
    i18n::use_translation,
};
use shared::model::{
    ChannelMemberRefDto, FailoverGroupHealthDto, FailoverGroupMemberDto, MemberHealthDto, MemberSelectorDto,
    SelectorReportDto, SelectorStatus, TargetFailoverOverridesDto,
};
use std::{cell::RefCell, collections::HashSet, rc::Rc};
use yew::prelude::*;

define_table_columns! {
    enum MemberColumn {
        Handle => ("handle", "LABEL.FAILOVER_GROUPS_COL_ORDER") { can_hide: false },
        Position => ("position", "LABEL.FAILOVER_GROUPS_COL_POSITION") { can_hide: false },
        Input => ("input", "LABEL.FAILOVER_GROUPS_COL_INPUT"),
        Title => ("title", "LABEL.FAILOVER_GROUPS_COL_TITLE") { can_hide: false },
        Resolution => ("resolution", "LABEL.FAILOVER_GROUPS_COL_RESOLUTION"),
        Codec => ("codec", "LABEL.FAILOVER_GROUPS_COL_CODEC"),
        Bitrate => ("bitrate", "LABEL.FAILOVER_GROUPS_COL_BITRATE"),
        Qos => ("qos", "LABEL.FAILOVER_GROUPS_COL_QOS"),
        Circuit => ("circuit", "LABEL.FAILOVER_GROUPS_COL_CIRCUIT"),
        Slots => ("slots", "LABEL.FAILOVER_GROUPS_COL_SLOTS"),
        Actions => ("actions", "LABEL.FAILOVER_GROUPS_COL_ACTIONS") { can_hide: false },
    }
}

const NO_VALUE: &str = "\u{2014}";

/// The text, or a dash when it is missing or empty.
fn or_dash(text: Option<String>) -> String {
    text.filter(|text| !text.is_empty()).unwrap_or_else(|| NO_VALUE.to_string())
}

/// What a member action asks for; the position is the index in the visible member list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberAction {
    Up,
    Down,
    First,
    Remove,
    Exclude,
    /// Drag and drop: move the member to this index.
    MoveTo(usize),
}

/// The draft operation for `action` on the member at `index` of `refs` (the visible members in order).
pub fn member_action_op(
    group: &GroupRef,
    refs: &[ChannelMemberRefDto],
    index: usize,
    action: MemberAction,
    membership: &Membership,
) -> Option<DraftOp> {
    let member = refs.get(index)?.clone();
    let reorder = |to: usize| {
        (to != index && to < refs.len()).then(|| DraftOp::Reorder {
            group: group.clone(),
            from: index,
            to,
            current: refs.to_vec(),
        })
    };
    match action {
        MemberAction::Up => reorder(index.checked_sub(1)?),
        MemberAction::Down => reorder(index + 1),
        MemberAction::MoveTo(to) => reorder(to),
        MemberAction::First => {
            (index > 0).then(|| DraftOp::MoveFirst { group: group.clone(), index, current: refs.to_vec() })
        }
        MemberAction::Remove => Some(DraftOp::RemoveMember { group: group.clone(), member }),
        MemberAction::Exclude => {
            Some(DraftOp::ExcludeMember { groups: holders_with_current(membership, &member, group), member })
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MemberRow {
    pub index: usize,
    pub member: FailoverGroupMemberDto,
    pub health: Option<MemberHealthDto>,
}

/// Whether reordering in the resolved-member table is disabled for `group`:
/// true for manual groups with any dynamic selector and auto groups whose override `order` contains a dynamic selector.
pub fn member_reorder_disabled(draft: &TargetFailoverOverridesDto, group: &GroupRef) -> bool {
    match group {
        GroupRef::Manual(id) => draft
            .groups
            .iter()
            .find(|entry| entry.id == *id)
            .is_some_and(|entry| entry.members.iter().any(MemberSelectorDto::is_dynamic)),
        GroupRef::Auto(key) => draft
            .auto_overrides
            .iter()
            .find(|entry| entry.auto_key == *key)
            .is_some_and(|entry| entry.order.iter().any(MemberSelectorDto::is_dynamic)),
    }
}

/// Whether `member` in `group` was produced by a dynamic selector rather than a static reference.
/// Auto-group members can always be moved or removed via `add`/`remove`, so this returns `false` for auto groups.
pub fn is_dynamic_member(
    draft: &TargetFailoverOverridesDto,
    group: &GroupRef,
    member: &ChannelMemberRefDto,
    reports: &[SelectorReportDto],
) -> bool {
    let GroupRef::Manual(id) = group else {
        return false;
    };
    let Some(manual) = draft.groups.iter().find(|entry| entry.id == *id) else {
        return false;
    };
    for (idx, selector) in manual.members.iter().enumerate() {
        if selector.as_static_ref().as_ref() == Some(member) {
            return false;
        }
        if selector.is_dynamic()
            && reports.iter().any(|report| {
                report.manual
                    && report.group == *id
                    && report.index == idx
                    && report.status == SelectorStatus::Resolved
                    && report.matched.contains(member)
            })
        {
            return true;
        }
    }
    !manual.members.iter().any(|selector| selector.as_static_ref().as_ref() == Some(member))
}

/// Pairs every visible member with its health entry, when health is known.
pub fn member_rows(members: &[FailoverGroupMemberDto], health: Option<&FailoverGroupHealthDto>) -> Vec<Rc<MemberRow>> {
    members
        .iter()
        .enumerate()
        .map(|(index, member)| {
            let health = health
                .and_then(|health| health.members.iter().find(|entry| entry.member_ref == member.member_ref))
                .cloned();
            Rc::new(MemberRow { index, member: member.clone(), health })
        })
        .collect()
}

type DragState = Rc<RefCell<Option<usize>>>;

/// Every cell of a row accepts a dragged member, so the whole row is a drop target.
fn drop_cell(content: Html, index: usize, drag: &DragState, on_move: &Callback<(usize, usize)>, enabled: bool) -> Html {
    if !enabled {
        return content;
    }
    let ondragover = Callback::from(|event: DragEvent| event.prevent_default());
    let ondrop = {
        let drag = drag.clone();
        let on_move = on_move.clone();
        Callback::from(move |event: DragEvent| {
            event.prevent_default();
            if let Some(from) = drag.borrow_mut().take() {
                on_move.emit((from, index));
            }
        })
    };
    html! { <div class="tp__failover-groups__cell" ondragover={ondragover} ondrop={ondrop}>{ content }</div> }
}

#[derive(Properties, PartialEq)]
pub struct MemberTableProps {
    pub group: GroupRef,
    pub members: Rc<Vec<FailoverGroupMemberDto>>,
    pub membership: Rc<Membership>,
    pub health: Option<Rc<FailoverGroupHealthDto>>,
    pub read_only: bool,
    pub reorder_disabled: bool,
    pub dynamic_members: Rc<HashSet<ChannelMemberRefDto>>,
    /// The shown members are out of date with the draft; actions wait for the new preview.
    pub busy: bool,
    pub on_op: Callback<DraftOp>,
    pub on_move_to: Callback<ChannelMemberRefDto>,
}

#[component]
pub fn MemberTable(props: &MemberTableProps) -> Html {
    let translate = use_translation();
    let columns = use_memo((), |()| MemberColumn::columns());
    let drag: DragState = use_mut_ref(|| None);
    let rows = use_memo((props.members.clone(), props.health.clone()), |(members, health)| {
        member_rows(members, health.as_deref())
    });

    let on_action = {
        let group = props.group.clone();
        let members = props.members.clone();
        let membership = props.membership.clone();
        let dynamic_members = props.dynamic_members.clone();
        let on_op = props.on_op.clone();
        let on_move_to = props.on_move_to.clone();
        let busy = props.busy;
        let reorder_disabled = props.reorder_disabled;
        Callback::from(move |(index, action): (usize, Option<MemberAction>)| {
            if busy {
                return;
            }
            let refs: Vec<ChannelMemberRefDto> = members.iter().map(|member| member.member_ref.clone()).collect();
            let Some(member_ref) = refs.get(index) else { return };
            let is_dynamic = dynamic_members.contains(member_ref);
            match action {
                Some(MemberAction::Up | MemberAction::Down | MemberAction::First | MemberAction::MoveTo(_))
                    if reorder_disabled => {}
                Some(MemberAction::Remove) | None if is_dynamic => {}
                Some(action) => {
                    if let Some(op) = member_action_op(&group, &refs, index, action, &membership) {
                        on_op.emit(op);
                    }
                }
                None => on_move_to.emit(member_ref.clone()),
            }
        })
    };

    let render_header_cell = make_translated_header_callback(translate.clone(), |index| {
        MemberColumn::from_index(index).map(MemberColumn::header_label)
    });

    let definition = {
        let columns = columns.clone();
        let translate = translate.clone();
        let read_only = props.read_only;
        let reorder_disabled = props.reorder_disabled;
        let dynamic_members = props.dynamic_members.clone();
        use_memo(
            (rows.clone(), read_only, reorder_disabled, dynamic_members, on_action.clone()),
            move |(rows, read_only, reorder_disabled, dynamic_members, on_action)| {
                let read_only = *read_only;
                let can_reorder = !read_only && !*reorder_disabled;
                let last = rows.len().saturating_sub(1);
                let on_move = {
                    let on_action = on_action.clone();
                    Callback::from(move |(from, to): (usize, usize)| {
                        on_action.emit((from, Some(MemberAction::MoveTo(to))));
                    })
                };
                let render_data_cell = {
                    let drag = drag.clone();
                    let on_action = on_action.clone();
                    let translate = translate.clone();
                    let dynamic_members = dynamic_members.clone();
                    Callback::<(usize, usize, Rc<MemberRow>), Html>::from(
                        move |(_, col, row): (usize, usize, Rc<MemberRow>)| {
                            let index = row.index;
                            let health = row.health.as_ref();
                            let is_dynamic = dynamic_members.contains(&row.member.member_ref);
                            let content = match MemberColumn::from_index(col) {
                                Some(MemberColumn::Handle) if can_reorder => {
                                    let ondragstart = {
                                        let drag = drag.clone();
                                        Callback::from(move |event: DragEvent| {
                                            *drag.borrow_mut() = Some(index);
                                            if let Some(transfer) = event.data_transfer() {
                                                transfer.set_effect_allowed("move");
                                                let _ = transfer.set_data("text/plain", &index.to_string());
                                            }
                                        })
                                    };
                                    let ondragend = {
                                        let drag = drag.clone();
                                        Callback::from(move |_: DragEvent| *drag.borrow_mut() = None)
                                    };
                                    html! {
                                        <span class="tp__failover-groups__drag-handle" draggable="true"
                                            title={translate.t("LABEL.FAILOVER_GROUPS_DRAG")}
                                            ondragstart={ondragstart} ondragend={ondragend}>
                                            <AppIcon name="DragHandle"/>
                                        </span>
                                    }
                                }
                                Some(MemberColumn::Position) => {
                                    let step =
                                        |name: &'static str, icon: &'static str, hint: &str, action, disabled: bool| {
                                            let on_action = on_action.clone();
                                            html! {
                                                <IconButton name={name} icon={icon} hint={hint.to_string()}
                                                    aria_label={Some(hint.to_string())}
                                                    class={if disabled { "disabled" } else { "" }}
                                                    onclick={Callback::from(move |_| {
                                                        if !disabled {
                                                            on_action.emit((index, Some(action)));
                                                        }
                                                    })}/>
                                            }
                                        };
                                    html! {
                                        <span class="tp__failover-groups__position">
                                            { index + 1 }
                                            if can_reorder {
                                                { step("up", "ArrowUp", &translate.t("LABEL.FAILOVER_GROUPS_MOVE_UP"),
                                                    MemberAction::Up, index == 0) }
                                                { step("down", "ArrowDown", &translate.t("LABEL.FAILOVER_GROUPS_MOVE_DOWN"),
                                                    MemberAction::Down, index == last) }
                                            }
                                        </span>
                                    }
                                }
                                Some(MemberColumn::Input) => html! { &row.member.input_name },
                                Some(MemberColumn::Title) => html! { &row.member.title },
                                Some(MemberColumn::Resolution) => {
                                    html! { or_dash(health.and_then(|h| h.resolution.as_ref().map(ToString::to_string))) }
                                }
                                Some(MemberColumn::Codec) => {
                                    html! { or_dash(health.and_then(|h| h.codec.as_ref().map(ToString::to_string))) }
                                }
                                Some(MemberColumn::Bitrate) => {
                                    html! { or_dash(health.and_then(|h| bitrate_label(h.bitrate_kbps))) }
                                }
                                Some(MemberColumn::Qos) => {
                                    html! { health.map_or_else(|| NO_VALUE.to_string(), |h| qos_label(h.qos_24h, h.qos_7d)) }
                                }
                                Some(MemberColumn::Circuit) => match health {
                                    Some(h) => html! {
                                        <span class={classes!("tp__failover-groups__health",
                                            format!("tp__failover-groups__health--{}", health_class(&h.circuit, &h.input_circuit, h.failure_streak)))}>
                                            <span class="tp__failover-groups__health-dot" aria-hidden="true"></span>
                                            { translate.t(circuit_label_key(&h.circuit)) }
                                        </span>
                                    },
                                    None => html! { NO_VALUE },
                                },
                                Some(MemberColumn::Slots) => {
                                    html! { health.map_or_else(|| NO_VALUE.to_string(), |h| slots_label(h.slots_used, h.slots_max)) }
                                }
                                Some(MemberColumn::Actions) if !read_only => {
                                    let mut opts = Vec::new();
                                    if can_reorder {
                                        opts.push(("up", "LABEL.FAILOVER_GROUPS_MOVE_UP"));
                                        opts.push(("down", "LABEL.FAILOVER_GROUPS_MOVE_DOWN"));
                                        opts.push(("first", "LABEL.FAILOVER_GROUPS_MOVE_FIRST"));
                                    }
                                    if !is_dynamic {
                                        opts.push(("move_to", "LABEL.FAILOVER_GROUPS_MOVE_TO"));
                                        opts.push(("remove", "LABEL.FAILOVER_GROUPS_REMOVE_MEMBER"));
                                    }
                                    opts.push(("exclude", "LABEL.FAILOVER_GROUPS_EXCLUDE_MEMBER"));
                                    let options = Rc::new(
                                        opts.into_iter()
                                            .map(|(id, key)| DropDownOption::new(id, html! { translate.t(key) }, false))
                                            .collect::<Vec<_>>(),
                                    );
                                    let on_select = {
                                        let on_action = on_action.clone();
                                        Callback::from(
                                            move |(_, selection): (
                                                String,
                                                crate::app::components::DropDownSelection,
                                            )| {
                                                let action = match selection_first(&selection) {
                                                    Some("up") => Some(MemberAction::Up),
                                                    Some("down") => Some(MemberAction::Down),
                                                    Some("first") => Some(MemberAction::First),
                                                    Some("remove") => Some(MemberAction::Remove),
                                                    Some("exclude") => Some(MemberAction::Exclude),
                                                    Some("move_to") => None,
                                                    _ => return,
                                                };
                                                on_action.emit((index, action));
                                            },
                                        )
                                    };
                                    html! {
                                        <DropDownIconButton name={format!("member-actions-{index}")} icon="Popup"
                                            aria_label={Some(translate.t("LABEL.FAILOVER_GROUPS_COL_ACTIONS"))}
                                            options={options} on_select={on_select}/>
                                    }
                                }
                                _ => html! {},
                            };
                            drop_cell(content, index, &drag, &on_move, can_reorder)
                        },
                    )
                };
                Rc::new(TableDefinition::<MemberRow> {
                    table_id: "failover_groups.members".into(),
                    columns: columns.clone(),
                    row_key: Callback::from(|(_, row): (usize, Rc<MemberRow>)| {
                        format!("{}/{}", row.member.member_ref.input, row.member.member_ref.stream_id).into()
                    }),
                    items: if rows.is_empty() { None } else { Some(rows.clone()) },
                    on_sort: Callback::noop(),
                    render_header_cell: render_header_cell.clone(),
                    render_data_cell,
                })
            },
        )
    };

    html! {
        <div class={classes!("tp__failover-groups__members", props.busy.then_some("tp__failover-groups__members--busy"))}>
            <Table::<MemberRow> definition={(*definition).clone()} />
        </div>
    }
}
