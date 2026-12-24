//! Detail of the selected group: metadata, policy and the member table.

use super::{
    candidate_panel::{holders_with_current, Membership},
    dialogs::{PickerDialog, PickerItem, RuleDialog},
    draft::{DraftOp, GroupMetaPatch, GroupRef},
    group_list::{origin_chip_class, origin_label_key, GroupRow, RowState},
    member_table::{is_dynamic_member, member_reorder_disabled, MemberTable},
    selector_table::SelectorTable,
};
use crate::{
    app::{
        components::{
            select::Select, selection_first, Chip, ConfirmDialog, DropDownOption, DropDownSelection, FieldLabel,
            TextButton, ToggleSwitch,
        },
        context::ConfigContext,
    },
    edit_field_text_option, generate_form_reducer,
    i18n::use_translation,
    model::DialogResult,
    use_default_form_reducer,
    utils::in_body,
};
use shared::model::{
    AppConfigDto, ChannelMemberRefDto, FailoverGroupDto, FailoverGroupHealthDto, FailoverGroupPolicy,
    MemberSelectorDto, SelectorReportDto, TargetFailoverOverridesDto,
};
use std::{
    collections::{BTreeSet, HashSet},
    rc::Rc,
    str::FromStr,
};
use yew::prelude::*;

/// Metadata overrides of a group as the draft stores them; the type name is the prefix of the field ids used for
/// labels and explanations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FailoverGroupMeta {
    pub name: Option<String>,
    pub logo: Option<String>,
    pub epg_channel_id: Option<String>,
    pub playlist_group: Option<String>,
}

generate_form_reducer!(
    state: FailoverGroupMetaFormState { form: FailoverGroupMeta },
    action_name: FailoverGroupMetaFormAction,
    fields {
        Name => name: Option<String>,
        Logo => logo: Option<String>,
        EpgChannelId => epg_channel_id: Option<String>,
        PlaylistGroup => playlist_group: Option<String>,
    }
);

fn trimmed(value: &Option<String>) -> Option<String> {
    value.as_deref().map(str::trim).filter(|text| !text.is_empty()).map(str::to_string)
}

impl FailoverGroupMeta {
    /// The values the draft would store for this form content.
    pub fn normalized(&self) -> Self {
        Self {
            name: trimmed(&self.name),
            logo: trimmed(&self.logo),
            epg_channel_id: trimmed(&self.epg_channel_id),
            playlist_group: trimmed(&self.playlist_group),
        }
    }

    pub fn into_patch(self) -> GroupMetaPatch {
        GroupMetaPatch {
            name: self.name,
            logo: self.logo,
            epg_channel_id: self.epg_channel_id,
            playlist_group: self.playlist_group,
        }
    }
}

/// The metadata the draft stores for `group`.
pub fn meta_of(draft: &TargetFailoverOverridesDto, group: &GroupRef) -> FailoverGroupMeta {
    match group {
        GroupRef::Auto(key) => draft
            .auto_overrides
            .iter()
            .find(|entry| entry.auto_key == *key)
            .map(|entry| FailoverGroupMeta {
                name: entry.name.clone(),
                logo: entry.logo.clone(),
                epg_channel_id: entry.epg_channel_id.clone(),
                playlist_group: entry.playlist_group.clone(),
            })
            .unwrap_or_default(),
        GroupRef::Manual(id) => draft
            .groups
            .iter()
            .find(|entry| entry.id == *id)
            .map(|entry| FailoverGroupMeta {
                name: Some(entry.name.clone()),
                logo: entry.logo.clone(),
                epg_channel_id: entry.epg_channel_id.clone(),
                playlist_group: entry.playlist_group.clone(),
            })
            .unwrap_or_default(),
    }
}

/// The policy override the draft stores for `group`; `None` follows the target.
pub fn policy_of(draft: &TargetFailoverOverridesDto, group: &GroupRef) -> Option<FailoverGroupPolicy> {
    match group {
        GroupRef::Auto(key) => draft.auto_overrides.iter().find(|entry| entry.auto_key == *key).and_then(|e| e.policy),
        GroupRef::Manual(id) => draft.groups.iter().find(|entry| entry.id == *id).and_then(|entry| entry.policy),
    }
}

const POLICY_DEFAULT: &str = "default";

#[derive(Properties, PartialEq)]
struct GroupMetaFormProps {
    initial: FailoverGroupMeta,
    on_change: Callback<FailoverGroupMeta>,
}

/// Form of the metadata overrides. Edits are reported as soon as they change the stored values; changes that come
/// from the draft (undo, reload) replace the form content unless they only echo what the form reported itself.
#[component]
fn GroupMetaForm(props: &GroupMetaFormProps) -> Html {
    let translate = use_translation();
    let form_state: UseReducerHandle<FailoverGroupMetaFormState> =
        use_default_form_reducer!(FailoverGroupMetaFormState { form: props.initial.clone() });
    let synced = use_mut_ref(|| props.initial.clone());
    let reported = use_mut_ref(Vec::<FailoverGroupMeta>::new);

    {
        let form_state = form_state.clone();
        let synced = synced.clone();
        let reported = reported.clone();
        use_effect_with(props.initial.clone(), move |initial| {
            if *synced.borrow() != *initial {
                *synced.borrow_mut() = initial.clone();
                let echo = reported.borrow().iter().position(|value| value == initial);
                if let Some(position) = echo {
                    reported.borrow_mut().drain(..=position);
                } else {
                    reported.borrow_mut().clear();
                    if form_state.form.normalized() != *initial {
                        form_state.dispatch(FailoverGroupMetaFormAction::SetAll(initial.clone()));
                    }
                }
            }
            || ()
        });
    }
    {
        let on_change = props.on_change.clone();
        let synced = synced.clone();
        let reported = reported.clone();
        use_effect_with(form_state.form.clone(), move |form| {
            let normalized = form.normalized();
            if normalized != *synced.borrow() {
                reported.borrow_mut().push(normalized);
                on_change.emit(form.clone());
            }
            || ()
        });
    }

    html! {
        <div class="tp__failover-groups__meta">
            { edit_field_text_option!(form_state, translate.t("LABEL.NAME"), name, FailoverGroupMetaFormAction::Name) }
            { edit_field_text_option!(form_state, translate.t("LABEL.LOGO"), logo, FailoverGroupMetaFormAction::Logo) }
            { edit_field_text_option!(form_state, translate.t("LABEL.EPG_CHANNEL_ID"), epg_channel_id,
                FailoverGroupMetaFormAction::EpgChannelId) }
            { edit_field_text_option!(form_state, translate.t("LABEL.FAILOVER_GROUPS_PLAYLIST_GROUP"), playlist_group,
                FailoverGroupMetaFormAction::PlaylistGroup) }
        </div>
    }
}

fn collect_known_inputs(
    target: &str,
    config: Option<&AppConfigDto>,
    draft: &TargetFailoverOverridesDto,
    membership: &Membership,
    dto: Option<&FailoverGroupDto>,
) -> Vec<String> {
    let mut inputs = BTreeSet::new();
    let mut push = |name: &str| {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            inputs.insert(trimmed.to_string());
        }
    };
    for member in membership.keys() {
        push(&member.input);
    }
    if let Some(dto) = dto {
        for member in &dto.members {
            push(&member.member_ref.input);
        }
    }
    for group in &draft.groups {
        for sel in &group.members {
            push(&sel.input);
        }
    }
    for entry in &draft.auto_overrides {
        for sel in &entry.order {
            push(&sel.input);
        }
        for member in entry.add.iter().chain(&entry.remove) {
            push(&member.input);
        }
    }
    for member in &draft.excluded {
        push(&member.input);
    }
    if let Some(cfg) = config {
        for source in &cfg.sources.sources {
            if source.targets.iter().any(|t| t.name == target) {
                for input_name in &source.inputs {
                    push(input_name);
                    if let Some(input_cfg) = cfg.sources.get_input(input_name) {
                        if let Some(aliases) = &input_cfg.aliases {
                            for alias in aliases {
                                push(&alias.name);
                            }
                        }
                    }
                }
            }
        }
    }
    inputs.into_iter().collect()
}

#[derive(Properties, PartialEq)]
pub struct GroupDetailProps {
    pub target: String,
    pub group: GroupRef,
    pub row: Option<GroupRow>,
    pub dto: Option<Rc<FailoverGroupDto>>,
    pub draft: Rc<TargetFailoverOverridesDto>,
    pub selector_reports: Option<Rc<Vec<SelectorReportDto>>>,
    pub membership: Rc<Membership>,
    pub health: Option<Rc<FailoverGroupHealthDto>>,
    /// All rows of the list, the targets of "move to".
    pub rows: Rc<Vec<GroupRow>>,
    pub read_only: bool,
    pub busy: bool,
    pub on_op: Callback<DraftOp>,
    pub on_back: Callback<()>,
    pub on_re_enable: Callback<ChannelMemberRefDto>,
}

#[component]
pub fn GroupDetail(props: &GroupDetailProps) -> Html {
    let translate = use_translation();
    let config_ctx = use_context::<ConfigContext>();
    let moving = use_state(|| None::<ChannelMemberRefDto>);
    let confirm_delete = use_state(|| false);
    let rule_dialog = use_state(|| None::<(Option<usize>, Option<MemberSelectorDto>)>);
    let group = &props.group;
    let is_manual = matches!(group, GroupRef::Manual(_));
    let state = props.row.as_ref().map_or(RowState::Active, |row| row.state);
    let title = props
        .dto
        .as_ref()
        .map(|dto| dto.name.clone())
        .or_else(|| props.row.as_ref().map(|row| row.name.clone()))
        .unwrap_or_default();
    let has_override =
        matches!(group, GroupRef::Auto(key) if props.draft.auto_overrides.iter().any(|e| e.auto_key == *key));
    let editable = !props.read_only;

    let on_meta = {
        let on_op = props.on_op.clone();
        let group = group.clone();
        Callback::from(move |meta: FailoverGroupMeta| {
            on_op.emit(DraftOp::SetMeta { group: group.clone(), patch: meta.into_patch() });
        })
    };

    let policy = policy_of(&props.draft, group);
    let policy_options = Rc::new(
        std::iter::once((POLICY_DEFAULT.to_string(), translate.t("LABEL.FAILOVER_GROUPS_GLOBAL"), policy.is_none()))
            .chain(
                FailoverGroupPolicy::ALL
                    .iter()
                    .map(|option| (option.to_string(), option.to_string(), policy == Some(*option))),
            )
            .map(|(id, label, selected)| DropDownOption::new(&id, html! { label }, selected))
            .collect::<Vec<_>>(),
    );
    let on_policy = {
        let on_op = props.on_op.clone();
        let group = group.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| {
            let Some(id) = selection_first(&selection) else { return };
            let policy = if id == POLICY_DEFAULT { None } else { FailoverGroupPolicy::from_str(id).ok() };
            on_op.emit(DraftOp::SetPolicy { group: group.clone(), policy });
        })
    };

    let on_reset = {
        let on_op = props.on_op.clone();
        let key = match group {
            GroupRef::Auto(key) => Some(key.clone()),
            GroupRef::Manual(_) => None,
        };
        Callback::from(move |_: String| {
            if let Some(auto_key) = key.clone() {
                on_op.emit(DraftOp::ResetAuto { auto_key });
            }
        })
    };
    let on_dissolve = {
        let on_op = props.on_op.clone();
        let group = group.clone();
        let confirm_delete = confirm_delete.clone();
        Callback::from(move |_: String| {
            if matches!(group, GroupRef::Manual(_)) {
                confirm_delete.set(true);
            } else {
                on_op.emit(DraftOp::Dissolve { group: group.clone() });
            }
        })
    };
    let on_delete_confirmed = {
        let on_op = props.on_op.clone();
        let group = group.clone();
        let confirm_delete = confirm_delete.clone();
        Callback::from(move |result: DialogResult| {
            confirm_delete.set(false);
            if result == DialogResult::Ok {
                on_op.emit(DraftOp::Dissolve { group: group.clone() });
            }
        })
    };
    let on_move_to = {
        let moving = moving.clone();
        Callback::from(move |member: ChannelMemberRefDto| moving.set(Some(member)))
    };
    let targets: Vec<&GroupRow> =
        props.rows.iter().filter(|row| row.state == RowState::Active && row.group != *group).collect();
    let on_move_pick = {
        let moving = moving.clone();
        let on_op = props.on_op.clone();
        let current = group.clone();
        let membership = props.membership.clone();
        let targets: Vec<GroupRef> = targets.iter().map(|row| row.group.clone()).collect();
        Callback::from(move |index: String| {
            if let (Some(member), Some(to)) =
                ((*moving).clone(), index.parse::<usize>().ok().and_then(|i| targets.get(i)))
            {
                let from = holders_with_current(&membership, &member, &current);
                on_op.emit(DraftOp::MoveMember { from, to: to.clone(), member });
            }
            moving.set(None);
        })
    };
    let on_move_cancel = {
        let moving = moving.clone();
        Callback::from(move |()| moving.set(None))
    };

    let members = props.dto.as_ref().map(|dto| Rc::new(dto.members.clone())).unwrap_or_default();
    let unresolved = props.dto.as_ref().map(|dto| dto.unresolved.clone()).unwrap_or_default();
    let reorder_disabled = member_reorder_disabled(&props.draft, group);
    let reports_slice = props.selector_reports.as_deref().map_or(&[][..], Vec::as_slice);
    let dynamic_members = Rc::new(
        members
            .iter()
            .filter(|member| is_dynamic_member(&props.draft, group, &member.member_ref, reports_slice))
            .map(|member| member.member_ref.clone())
            .collect::<HashSet<_>>(),
    );

    let manual_group = match group {
        GroupRef::Manual(id) => props.draft.groups.iter().find(|entry| entry.id == *id),
        GroupRef::Auto(_) => None,
    };
    let auto_dynamic_order = match group {
        GroupRef::Auto(key) => props
            .draft
            .auto_overrides
            .iter()
            .find(|entry| entry.auto_key == *key)
            .filter(|entry| entry.order.iter().any(MemberSelectorDto::is_dynamic))
            .map(|entry| Rc::new(entry.order.clone())),
        GroupRef::Manual(_) => None,
    };

    let on_shared = {
        let on_op = props.on_op.clone();
        let manual_id = match group {
            GroupRef::Manual(id) => Some(id.clone()),
            GroupRef::Auto(_) => None,
        };
        Callback::from(move |shared: bool| {
            if let Some(id) = manual_id.as_ref() {
                on_op.emit(DraftOp::SetShared { group: id.clone(), shared });
            }
        })
    };
    let on_add_rule = {
        let rule_dialog = rule_dialog.clone();
        Callback::from(move |()| rule_dialog.set(Some((None, None))))
    };
    let on_edit_rule = {
        let rule_dialog = rule_dialog.clone();
        Callback::from(move |(index, selector): (usize, MemberSelectorDto)| {
            rule_dialog.set(Some((Some(index), Some(selector))));
        })
    };
    let on_rule_save = {
        let rule_dialog = rule_dialog.clone();
        let on_op = props.on_op.clone();
        let manual_id = match group {
            GroupRef::Manual(id) => Some(id.clone()),
            GroupRef::Auto(_) => None,
        };
        Callback::from(move |selector: MemberSelectorDto| {
            if let (Some(id), Some((edit_index, _))) = (manual_id.as_ref(), (*rule_dialog).as_ref()) {
                on_op.emit(DraftOp::SetSelector { group: id.clone(), index: *edit_index, selector });
            }
            rule_dialog.set(None);
        })
    };
    let on_rule_cancel = {
        let rule_dialog = rule_dialog.clone();
        Callback::from(move |()| rule_dialog.set(None))
    };
    let known_inputs = Rc::new(collect_known_inputs(
        &props.target,
        config_ctx.as_ref().and_then(|ctx| ctx.config.as_deref()),
        &props.draft,
        &props.membership,
        props.dto.as_deref(),
    ));

    html! {
        <div class="tp__failover-groups__detail">
            <div class="tp__failover-groups__detail-header">
                <TextButton name="back" icon="Back" class="tp__failover-groups__back"
                    title={translate.t("LABEL.BACK")} onclick={props.on_back.reform(|_: String| ())}/>
                <h3>{ title }</h3>
                if let Some(row) = props.row.as_ref() {
                    <Chip class={Some(origin_chip_class(row.origin).to_string())}
                        label={translate.t(match row.state {
                            RowState::Active => origin_label_key(row.origin),
                            RowState::Inactive => "LABEL.FAILOVER_GROUPS_INACTIVE",
                            RowState::Dissolved => "LABEL.FAILOVER_GROUPS_DISSOLVED",
                        })}/>
                }
                if editable && (has_override || state == RowState::Dissolved) {
                    <TextButton name="reset" icon="Refresh"
                        title={translate.t("LABEL.FAILOVER_GROUPS_RESET_AUTO")} onclick={on_reset}/>
                }
            </div>
            if state == RowState::Dissolved {
                <p class="tp__failover-groups__notice">{ translate.t("MESSAGES.FAILOVER_GROUPS_DISSOLVED_HINT") }</p>
            } else {
                if state == RowState::Inactive {
                    <p class="tp__failover-groups__notice">{ translate.t("MESSAGES.FAILOVER_GROUPS_INACTIVE_HINT") }</p>
                }
                if let Some(dto) = props.dto.as_ref() {
                    <dl class="tp__failover-groups__summary" aria-label={translate.t("LABEL.FAILOVER_GROUPS_CURRENT_VALUES")}>
                        <dt>{ translate.t("LABEL.NAME") }</dt><dd>{ &dto.name }</dd>
                        <dt>{ translate.t("LABEL.EPG_CHANNEL_ID") }</dt><dd>{ dto.epg_channel_id.clone().unwrap_or_default() }</dd>
                        <dt>{ translate.t("LABEL.FAILOVER_GROUPS_PLAYLIST_GROUP") }</dt><dd>{ dto.playlist_group.clone().unwrap_or_default() }</dd>
                        <dt>{ translate.t("LABEL.FAILOVER_GROUPS_POLICY") }</dt><dd>{ dto.policy.to_string() }</dd>
                    </dl>
                }
                if editable {
                    <GroupMetaForm key={format!("{group:?}")} initial={meta_of(&props.draft, group)} on_change={on_meta}/>
                    <div class="tp__form-field tp__form-field__text">
                        <FieldLabel label={translate.t("LABEL.FAILOVER_GROUPS_POLICY")}
                            field_id="FAILOVER_GROUP_META.POLICY"/>
                        <Select name="FAILOVER_GROUP_META.POLICY" aria_label={Some(translate.t("LABEL.FAILOVER_GROUPS_POLICY"))} multi_select={false} on_select={on_policy}
                            options={policy_options}/>
                    </div>
                }
                if let Some(manual) = manual_group {
                    <div class="tp__form-field tp__form-field__bool">
                        <ToggleSwitch
                            value={manual.shared}
                            readonly={!editable}
                            input_id={Some("FAILOVER_GROUP_META.SHARED".to_string())}
                            aria_label={Some(translate.t("LABEL.FAILOVER_GROUPS_SHARED"))}
                            on_change={on_shared}/>
                        <FieldLabel label={translate.t("LABEL.FAILOVER_GROUPS_SHARED")}
                            field_id="FAILOVER_GROUP_META.SHARED"/>
                    </div>
                    <SelectorTable
                        group_key={manual.id.clone()}
                        manual={true}
                        selectors={Rc::new(manual.members.clone())}
                        group_dto={props.dto.clone()}
                        selector_reports={props.selector_reports.clone()}
                        read_only={props.read_only}
                        on_op={props.on_op.clone()}
                        on_add={on_add_rule}
                        on_edit={on_edit_rule}/>
                } else if let (GroupRef::Auto(key), Some(order_selectors)) = (group, auto_dynamic_order) {
                    <SelectorTable
                        group_key={key.clone()}
                        manual={false}
                        selectors={order_selectors}
                        group_dto={props.dto.clone()}
                        selector_reports={props.selector_reports.clone()}
                        read_only={true}
                        on_op={Callback::noop()}
                        on_add={Callback::noop()}
                        on_edit={Callback::noop()}/>
                }
                <MemberTable
                    group={group.clone()}
                    members={members}
                    membership={props.membership.clone()}
                    health={props.health.clone()}
                    read_only={props.read_only}
                    reorder_disabled={reorder_disabled}
                    dynamic_members={dynamic_members}
                    busy={props.busy}
                    on_op={props.on_op.clone()}
                    on_move_to={on_move_to}
                    on_re_enable={props.on_re_enable.clone()}/>
                if !unresolved.is_empty() {
                    <div class="tp__failover-groups__unresolved">
                        <span>{ translate.t("LABEL.FAILOVER_GROUPS_UNRESOLVED") }</span>
                        { for unresolved.iter().map(|member| {
                            let label = format!("{}/{}", member.input, member.stream_id);
                            let on_op = props.on_op.clone();
                            let group = group.clone();
                            let member = member.clone();
                            html! {
                                <Chip key={label.clone()} label={label.clone()} removable={editable}
                                    on_remove={Callback::from(move |_: String| {
                                        on_op.emit(DraftOp::ForgetRef { group: group.clone(), member: member.clone() });
                                    })}/>
                            }
                        }) }
                    </div>
                }
                if editable {
                    <div class="tp__failover-groups__detail-footer">
                        <TextButton name="dissolve" icon="Delete" class="secondary"
                            title={translate.t(if is_manual { "LABEL.FAILOVER_GROUPS_DELETE_GROUP" } else { "LABEL.FAILOVER_GROUPS_DISSOLVE" })}
                            onclick={on_dissolve}/>
                    </div>
                }
            }
            if moving.is_some() {
                <PickerDialog
                    title={translate.t("LABEL.FAILOVER_GROUPS_MOVE_TO")}
                    items={targets.iter().enumerate()
                        .map(|(index, row)| PickerItem { id: index.to_string(), label: row.name.clone() })
                        .collect::<Vec<_>>()}
                    on_pick={on_move_pick}
                    on_cancel={on_move_cancel}/>
            }
            if *confirm_delete {
                { in_body(html! {
                    <ConfirmDialog title={translate.t("MESSAGES.FAILOVER_GROUPS_CONFIRM_DELETE_GROUP")}
                        ok_caption="LABEL.FAILOVER_GROUPS_DELETE_GROUP" cancel_caption="LABEL.CANCEL"
                        on_confirm={on_delete_confirmed}/>
                }) }
            }
            if let Some((edit_index, initial)) = (*rule_dialog).clone() {
                <RuleDialog
                    title={translate.t(if edit_index.is_some() {
                        "LABEL.FAILOVER_GROUPS_EDIT_RULE"
                    } else {
                        "LABEL.FAILOVER_GROUPS_ADD_RULE"
                    })}
                    initial={initial}
                    inputs={known_inputs}
                    on_save={on_rule_save}
                    on_cancel={on_rule_cancel}/>
            }
        </div>
    }
}
