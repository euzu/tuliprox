//! Member table of the selected group: order, health columns and the per-member actions.

use super::{
    candidate_panel::{holders_with_current, Membership},
    draft::{dynamic_rule_selects, DraftOp, GroupRef},
    health::{bitrate_label, can_re_enable_member, circuit_label_key, health_class, qos_label, slots_label},
};
use crate::{
    app::components::{
        define_table_columns, make_translated_header_callback,
        pointer_reorder::{move_item, use_pointer_reorder_with, PointerReorderOptions},
        selection_first, AppIcon, DropDownIconButton, DropDownOption, IconButton, Table, TableDefinition,
        TableRowReorder,
    },
    i18n::use_translation,
};
use shared::model::{
    ChannelMemberRefDto, FailoverGroupHealthDto, FailoverGroupMemberDto, MemberHealthDto, MemberSelectorDto,
    SelectorReportDto, TargetFailoverOverridesDto,
};
use std::{collections::HashSet, rc::Rc};
use yew::prelude::*;

define_table_columns! {
    enum MemberColumn {
        Handle => ("handle", "LABEL.FAILOVER_GROUPS_COL_ORDER") { can_hide: false },
        Position => ("position", "LABEL.FAILOVER_GROUPS_COL_POSITION") { can_hide: false },
        Input => ("input", "LABEL.FAILOVER_GROUPS_COL_INPUT"),
        Title => ("title", "LABEL.FAILOVER_GROUPS_COL_TITLE") { can_hide: false },
        Group => ("group", "LABEL.GROUP"),
        Resolution => ("resolution", "LABEL.FAILOVER_GROUPS_COL_RESOLUTION"),
        Fps => ("fps", "LABEL.FAILOVER_GROUPS_COL_FPS"),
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
    Last,
    Remove,
    Exclude,
    /// Drag and drop: move the member to this index.
    MoveTo(usize),
    /// Re-enable a paused member; not a draft change.
    ResetCircuit,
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
        MemberAction::Last => reorder(refs.len().checked_sub(1)?),
        MemberAction::Remove => Some(DraftOp::RemoveMember { group: group.clone(), member }),
        MemberAction::Exclude => {
            Some(DraftOp::ExcludeMember { groups: holders_with_current(membership, &member, group), member })
        }
        MemberAction::ResetCircuit => None,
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

/// Whether `member` in `group` is selected by a dynamic selector (even if a static reference also lists it).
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
    dynamic_rule_selects(draft, id, member, reports)
        || !manual.members.iter().any(|selector| selector.as_static_ref().as_ref() == Some(member))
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

/// Icon for a member that offers catch-up, or `None` when it does not.
pub fn member_archive_icon(member: &FailoverGroupMemberDto) -> Option<&'static str> {
    member.has_archive.then_some("Clock")
}

/// Playlist group of a member, or a dash when the group is not known.
pub fn member_group_label(member: &FailoverGroupMemberDto) -> String { or_dash(member.group.clone()) }

const MEMBER_ROW_ATTR: &str = "data-member-key";

/// Stable row key for a member reference (`input/stream_id`).
pub fn member_row_key(member_ref: &ChannelMemberRefDto) -> String {
    format!("{}/{}", member_ref.input, member_ref.stream_id)
}

/// Ordered row keys for `members`.
pub fn member_keys(members: &[FailoverGroupMemberDto]) -> Vec<String> {
    members.iter().map(|member| member_row_key(&member.member_ref)).collect()
}

/// Reorders `rows` to match `keys`, updating each row's displayed `index` and appending any unmatched rows.
pub fn reorder_rows_by_keys(rows: &[Rc<MemberRow>], keys: &[String]) -> Vec<Rc<MemberRow>> {
    let mut used = vec![false; rows.len()];
    let mut reordered = Vec::with_capacity(rows.len());
    for key in keys {
        if let Some((pos, row)) =
            rows.iter().enumerate().find(|(idx, row)| !used[*idx] && member_row_key(&row.member.member_ref) == *key)
        {
            used[pos] = true;
            let index = reordered.len();
            reordered.push(Rc::new(MemberRow { index, member: row.member.clone(), health: row.health.clone() }));
        }
    }
    for (idx, row) in rows.iter().enumerate() {
        if !used[idx] {
            let index = reordered.len();
            reordered.push(Rc::new(MemberRow { index, member: row.member.clone(), health: row.health.clone() }));
        }
    }
    reordered
}

/// Maps a reordered key list back to `(from, to)` indices in `base` when `dragged_key` moved cleanly to a new slot.
pub fn reorder_move_indices(base: &[String], reordered: &[String], dragged_key: &str) -> Option<(usize, usize)> {
    if base.len() != reordered.len() || base == reordered {
        return None;
    }
    let from = base.iter().position(|key| key == dragged_key)?;
    let to = reordered.iter().position(|key| key == dragged_key)?;
    if move_item(base, from, to).as_deref() == Some(reordered) {
        Some((from, to))
    } else {
        None
    }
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
    pub on_re_enable: Callback<ChannelMemberRefDto>,
}

/// Menu entries that change the place of the member at `index`; the ones without effect are left out.
fn move_options(index: usize, last: usize) -> impl Iterator<Item = (&'static str, &'static str)> {
    [
        (index > 0, "up", "LABEL.FAILOVER_GROUPS_MOVE_UP"),
        (index < last, "down", "LABEL.FAILOVER_GROUPS_MOVE_DOWN"),
        (index > 0, "first", "LABEL.FAILOVER_GROUPS_MOVE_FIRST"),
        (index < last, "last", "LABEL.FAILOVER_GROUPS_MOVE_LAST"),
    ]
    .into_iter()
    .filter_map(|(applies, id, key)| applies.then_some((id, key)))
}

#[component]
pub fn MemberTable(props: &MemberTableProps) -> Html {
    let translate = use_translation();
    let columns = use_memo((), |()| MemberColumn::columns());
    let can_reorder = !props.read_only && !props.reorder_disabled;
    let base_rows = use_memo((props.members.clone(), props.health.clone()), |(members, health)| {
        member_rows(members, health.as_deref())
    });
    let base_keys = use_memo(props.members.clone(), |members| member_keys(members));

    let drag_order = use_state(|| None::<Vec<String>>);
    let drag_order_ref = use_mut_ref(|| None::<Vec<String>>);
    let drag_base = use_mut_ref(|| None::<(GroupRef, Rc<Vec<String>>)>);
    let drag_cancelled = use_mut_ref(|| false);
    let prev_dragging = use_mut_ref(|| None::<String>);
    let is_dragging_ref = use_mut_ref(|| false);
    let prev_source = use_mut_ref(|| (props.group.clone(), base_keys.clone()));
    let latest_group = use_mut_ref(|| props.group.clone());
    *latest_group.borrow_mut() = props.group.clone();
    let latest_base_keys = use_mut_ref(|| base_keys.clone());
    *latest_base_keys.borrow_mut() = base_keys.clone();

    let source_changed = *prev_source.borrow() != (props.group.clone(), base_keys.clone());
    if source_changed || !can_reorder {
        let group_changed = prev_source.borrow().0 != props.group;
        *prev_source.borrow_mut() = (props.group.clone(), base_keys.clone());
        *drag_order_ref.borrow_mut() = None;
        if group_changed || !can_reorder {
            *drag_base.borrow_mut() = None;
        } else if drag_base.borrow().is_some() {
            *drag_base.borrow_mut() = Some((props.group.clone(), base_keys.clone()));
        }
        if drag_order.is_some() {
            drag_order.set(None);
        }
    }

    let effective_drag_order = if source_changed || !can_reorder { None } else { (*drag_order).clone() };
    let hook_ids = if can_reorder {
        effective_drag_order.as_ref().map_or_else(|| base_keys.clone(), |order| Rc::new(order.clone()))
    } else {
        Rc::new(Vec::new())
    };

    let reorder = {
        let on_drag_start = {
            let drag_base = drag_base.clone();
            let drag_cancelled = drag_cancelled.clone();
            let drag_order_ref = drag_order_ref.clone();
            let latest_group = latest_group.clone();
            let latest_base_keys = latest_base_keys.clone();
            Callback::from(move |()| {
                *drag_base.borrow_mut() = Some((latest_group.borrow().clone(), latest_base_keys.borrow().clone()));
                *drag_cancelled.borrow_mut() = false;
                *drag_order_ref.borrow_mut() = None;
            })
        };
        let on_cancel = {
            let drag_cancelled = drag_cancelled.clone();
            let drag_base = drag_base.clone();
            let drag_order_ref = drag_order_ref.clone();
            let drag_order = drag_order.clone();
            Callback::from(move |()| {
                *drag_cancelled.borrow_mut() = true;
                *drag_base.borrow_mut() = None;
                *drag_order_ref.borrow_mut() = None;
                drag_order.set(None);
            })
        };
        let on_reorder = {
            let drag_order_ref = drag_order_ref.clone();
            let drag_order = drag_order.clone();
            Callback::from(move |next: Vec<String>| {
                *drag_order_ref.borrow_mut() = Some(next.clone());
                drag_order.set(Some(next));
            })
        };
        use_pointer_reorder_with(
            hook_ids,
            MEMBER_ROW_ATTR,
            PointerReorderOptions {
                on_drag_start: Some(on_drag_start),
                on_cancel: Some(on_cancel),
                ..Default::default()
            },
            on_reorder,
        )
    };
    *is_dragging_ref.borrow_mut() = reorder.dragging.is_some();
    let reorder_ref = use_mut_ref(|| reorder.clone());
    *reorder_ref.borrow_mut() = reorder.clone();

    let rows =
        use_memo((base_rows, effective_drag_order, can_reorder), |(rows, drag_order, can_reorder)| match drag_order {
            Some(order) if *can_reorder => reorder_rows_by_keys(rows, order),
            _ => (**rows).clone(),
        });

    let on_action = {
        let group = props.group.clone();
        let members = props.members.clone();
        let membership = props.membership.clone();
        let dynamic_members = props.dynamic_members.clone();
        let on_op = props.on_op.clone();
        let on_move_to = props.on_move_to.clone();
        let on_re_enable = props.on_re_enable.clone();
        let busy = props.busy;
        let read_only = props.read_only;
        let reorder_disabled = props.reorder_disabled;
        let is_dragging_ref = is_dragging_ref.clone();
        Callback::from(move |(index, action): (usize, Option<MemberAction>)| {
            if busy || read_only || *is_dragging_ref.borrow() {
                return;
            }
            let refs: Vec<ChannelMemberRefDto> = members.iter().map(|member| member.member_ref.clone()).collect();
            let Some(member_ref) = refs.get(index) else { return };
            let is_dynamic = dynamic_members.contains(member_ref);
            match action {
                Some(
                    MemberAction::Up
                    | MemberAction::Down
                    | MemberAction::First
                    | MemberAction::Last
                    | MemberAction::MoveTo(_),
                ) if reorder_disabled => {}
                Some(MemberAction::Remove) | None if is_dynamic => {}
                Some(MemberAction::ResetCircuit) => on_re_enable.emit(member_ref.clone()),
                Some(action) => {
                    if let Some(op) = member_action_op(&group, &refs, index, action, &membership) {
                        on_op.emit(op);
                    }
                }
                None => on_move_to.emit(member_ref.clone()),
            }
        })
    };
    let latest_on_action = use_mut_ref(|| on_action.clone());
    *latest_on_action.borrow_mut() = on_action.clone();

    {
        let reorder_ref = reorder_ref.clone();
        use_effect_with(props.group.clone(), move |_| {
            reorder_ref.borrow().clear();
            || ()
        });
    }

    // Commit a completed drag once via on_action; live drag updates stay local until drop.
    {
        let prev_dragging = prev_dragging.clone();
        let drag_cancelled = drag_cancelled.clone();
        let drag_base = drag_base.clone();
        let drag_order_ref = drag_order_ref.clone();
        let drag_order = drag_order.clone();
        let latest_group = latest_group.clone();
        let latest_base_keys = latest_base_keys.clone();
        let latest_on_action = latest_on_action.clone();
        use_effect_with(reorder.dragging.clone(), move |dragging| {
            if let Some(id) = dragging {
                *prev_dragging.borrow_mut() = Some(id.clone());
            } else if let Some(dragged_key) = prev_dragging.borrow_mut().take() {
                let cancelled = std::mem::replace(&mut *drag_cancelled.borrow_mut(), false);
                let base = drag_base.borrow_mut().take();
                let final_order = drag_order_ref.borrow_mut().take();
                drag_order.set(None);
                if !cancelled {
                    if let (Some((base_group, base_keys)), Some(final_order)) = (base, final_order) {
                        if base_group == *latest_group.borrow() && base_keys == *latest_base_keys.borrow() {
                            if let Some((from, to)) = reorder_move_indices(&base_keys, &final_order, &dragged_key) {
                                latest_on_action.borrow().emit((from, Some(MemberAction::MoveTo(to))));
                            }
                        }
                    }
                }
            }
            || ()
        });
    }

    let render_header_cell = make_translated_header_callback(translate.clone(), |index| {
        MemberColumn::from_index(index).map(MemberColumn::header_label)
    });

    let definition = {
        let columns = columns.clone();
        let translate = translate.clone();
        let read_only = props.read_only;
        let reorder_disabled = props.reorder_disabled;
        let busy = props.busy;
        let dynamic_members = props.dynamic_members.clone();
        let reorder_ref = reorder_ref.clone();
        use_memo(
            (rows.clone(), read_only, reorder_disabled, busy, dynamic_members, on_action.clone()),
            move |(rows, read_only, reorder_disabled, busy, dynamic_members, on_action)| {
                let read_only = *read_only;
                let busy = *busy;
                let can_reorder = !read_only && !*reorder_disabled;
                let last = rows.len().saturating_sub(1);
                let render_data_cell = {
                    let on_action = on_action.clone();
                    let translate = translate.clone();
                    let dynamic_members = dynamic_members.clone();
                    let reorder_ref = reorder_ref.clone();
                    Callback::<(usize, usize, Rc<MemberRow>), Html>::from(
                        move |(_, col, row): (usize, usize, Rc<MemberRow>)| {
                            let index = row.index;
                            let health = row.health.as_ref();
                            let is_dynamic = dynamic_members.contains(&row.member.member_ref);
                            match MemberColumn::from_index(col) {
                                Some(MemberColumn::Handle) if can_reorder => {
                                    let key = member_row_key(&row.member.member_ref);
                                    let drag_label = translate.t("LABEL.FAILOVER_GROUPS_DRAG");
                                    let (onpointerdown, onkeydown) = if busy {
                                        (Callback::noop(), Callback::noop())
                                    } else {
                                        let reorder = reorder_ref.borrow();
                                        (reorder.handle_pointerdown(&key), reorder.handle_keydown(&key))
                                    };
                                    html! {
                                        <button type="button"
                                            class="tp__failover-groups__drag-handle tp__icon-button"
                                            disabled={busy}
                                            title={drag_label.clone()}
                                            aria-label={drag_label}
                                            onpointerdown={onpointerdown}
                                            onkeydown={onkeydown}>
                                            <AppIcon name="DragHandle"/>
                                        </button>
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
                                Some(MemberColumn::Title) => {
                                    let archive_label = translate.t("LABEL.FAILOVER_GROUPS_HAS_ARCHIVE");
                                    html! {
                                        <span class="tp__failover-groups__title">
                                            { &row.member.title }
                                            if let Some(icon) = member_archive_icon(&row.member) {
                                                <span class="tp__failover-groups__archive"
                                                    title={archive_label.clone()} aria-label={archive_label} role="img">
                                                    <AppIcon name={icon}/>
                                                </span>
                                            }
                                        </span>
                                    }
                                }
                                Some(MemberColumn::Group) => html! { member_group_label(&row.member) },
                                Some(MemberColumn::Resolution) => {
                                    let label =
                                        or_dash(health.and_then(|h| h.resolution.as_ref().map(ToString::to_string)));
                                    let size = health
                                        .and_then(|h| h.picture_size.as_ref())
                                        .map(|size| size.replace('x', " x "));
                                    html! { <span title={size}>{ label }</span> }
                                }
                                Some(MemberColumn::Fps) => html! { or_dash(health.and_then(|h| h.fps.clone())) },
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
                                    if can_re_enable_member(health) {
                                        opts.push(("re_enable", "LABEL.FAILOVER_GROUPS_RE_ENABLE_MEMBER"));
                                    }
                                    if can_reorder {
                                        opts.extend(move_options(index, last));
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
                                                    Some("last") => Some(MemberAction::Last),
                                                    Some("remove") => Some(MemberAction::Remove),
                                                    Some("exclude") => Some(MemberAction::Exclude),
                                                    Some("re_enable") => Some(MemberAction::ResetCircuit),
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
                            }
                        },
                    )
                };
                Rc::new(TableDefinition::<MemberRow> {
                    table_id: "failover_groups.members".into(),
                    columns: columns.clone(),
                    row_key: Callback::from(|(_, row): (usize, Rc<MemberRow>)| {
                        member_row_key(&row.member.member_ref).into()
                    }),
                    items: if rows.is_empty() { None } else { Some(rows.clone()) },
                    on_sort: Callback::noop(),
                    render_header_cell: render_header_cell.clone(),
                    render_data_cell,
                })
            },
        )
    };

    let row_reorder = can_reorder.then(|| TableRowReorder {
        row_attr: MEMBER_ROW_ATTR,
        list_ref: reorder.list_ref.clone(),
        dragging_key: reorder.dragging.clone(),
        on_pointer_move: reorder.on_pointer_move.clone(),
        on_pointer_up: reorder.on_pointer_up.clone(),
        on_pointer_cancel: reorder.on_pointer_cancel.clone(),
    });

    html! {
        <div class={classes!(
            "tp__failover-groups__members",
            props.busy.then_some("tp__failover-groups__members--busy"),
            reorder.dragging.is_some().then_some("tp__failover-groups__members--dragging"),
        )}>
            <Table::<MemberRow> definition={(*definition).clone()} row_reorder={row_reorder} />
        </div>
    }
}

#[cfg(test)]
#[path = "member_table.test.rs"]
mod tests;
