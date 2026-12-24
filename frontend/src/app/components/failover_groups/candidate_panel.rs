//! Channel catalog of the target: search, filter, paging and adding channels to the selected group.

use super::{
    dialogs::NameDialog,
    draft::{holds_dynamically, is_blocking_dynamic_holder, random_id_suffix, DraftOp, GroupRef},
    group_list::{group_ref_of, GroupRow, RowState},
    navigation::{
        focus_search_seed, merge_pinned_candidates, resolve_focus_lookup, take_channel_focus, ChannelPreselect,
        FocusLookupOutcome, NumberedChannel,
    },
};
use crate::{
    app::components::{
        define_table_columns, make_translated_header_callback, popup_menu::PopupMenuWidth, select::Select,
        selection_first, AppIcon, Chip, DropDownOption, DropDownSelection, IconButton, PagedTable, RadioButtonGroup,
        Search, TableDefinition, TextButton,
    },
    hooks::use_service_context,
    i18n::use_translation,
    services::FailoverService,
};
use shared::model::{
    AutoGroupOverrideDto, CandidateDto, CandidatePageDto, ChannelMemberRefDto, FailoverCandidateFilter,
    FailoverGroupListDto, FailoverGroupOrigin, MemberSelectorDto, SearchRequest, SelectorReportDto,
    TargetFailoverOverridesDto,
};
use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};
use wasm_bindgen_futures::spawn_local;
use yew::prelude::*;

const DEFAULT_PAGE_SIZE: u16 = 100;

define_table_columns! {
    enum CandidateColumn {
        Select => ("select", "LABEL.FAILOVER_GROUPS_COL_SELECT") { can_hide: false },
        Input => ("input", "LABEL.FAILOVER_GROUPS_COL_INPUT"),
        Title => ("title", "LABEL.FAILOVER_GROUPS_COL_TITLE") { can_hide: false },
        PlaylistGroup => ("playlist_group", "LABEL.FAILOVER_GROUPS_COL_PLAYLIST_GROUP"),
        Membership => ("membership", "LABEL.FAILOVER_GROUPS_COL_IN_GROUP"),
        Actions => ("actions", "LABEL.FAILOVER_GROUPS_COL_ACTIONS") { can_hide: false },
    }
}

/// All groups of the edited draft and resolved preview a channel currently belongs to.
pub type Membership = HashMap<ChannelMemberRefDto, Vec<(GroupRef, String)>>;

/// Group membership of every channel of the target. Collects static refs from manual groups, `add` entries from
/// automatic overrides, and resolved members from `preview` without duplicate group entries per channel.
pub fn membership_of(preview: Option<&FailoverGroupListDto>, draft: &TargetFailoverOverridesDto) -> Membership {
    let mut membership: Membership = HashMap::new();
    let mut push = |member: ChannelMemberRefDto, group: GroupRef, name: String| {
        let holders = membership.entry(member).or_default();
        if !holders.iter().any(|(existing, _)| existing == &group) {
            holders.push((group, name));
        }
    };
    for group in &draft.groups {
        let reference = GroupRef::Manual(group.id.clone());
        for member in group.members.iter().filter_map(MemberSelectorDto::as_static_ref) {
            push(member, reference.clone(), group.name.clone());
        }
    }
    // Reversed, so the first entry wins when a key is listed twice.
    let auto_names: HashMap<&str, &str> = preview
        .into_iter()
        .flat_map(|preview| &preview.groups)
        .rev()
        .filter(|group| group.origin != FailoverGroupOrigin::Manual)
        .map(|group| (group.key.as_str(), group.name.as_str()))
        .collect();
    let auto_overrides: HashMap<&str, &AutoGroupOverrideDto> =
        draft.auto_overrides.iter().rev().map(|entry| (entry.auto_key.as_str(), entry)).collect();
    let manual_ids: HashSet<&str> = draft.groups.iter().map(|group| group.id.as_str()).collect();
    let excluded: HashSet<&ChannelMemberRefDto> = draft.excluded.iter().collect();
    for entry in draft.auto_overrides.iter().filter(|entry| !entry.disabled && !entry.add.is_empty()) {
        let reference = GroupRef::Auto(entry.auto_key.clone());
        let name = auto_names
            .get(entry.auto_key.as_str())
            .map(|name| (*name).to_string())
            .or_else(|| entry.name.clone())
            .unwrap_or_else(|| entry.auto_key.clone());
        for member in &entry.add {
            push(member.clone(), reference.clone(), name.clone());
        }
    }
    for group in preview.into_iter().flat_map(|preview| &preview.groups) {
        let reference = group_ref_of(group);
        let auto_override = match &reference {
            GroupRef::Auto(key) => auto_overrides.get(key.as_str()).copied(),
            GroupRef::Manual(id) => {
                if !manual_ids.contains(id.as_str()) {
                    continue;
                }
                None
            }
        };
        if auto_override.is_some_and(|entry| entry.disabled) {
            continue;
        }
        for member in &group.members {
            if auto_override.is_some_and(|entry| entry.remove.contains(&member.member_ref))
                || (auto_override.is_none_or(|entry| !entry.add.contains(&member.member_ref))
                    && excluded.contains(&member.member_ref))
            {
                continue;
            }
            push(member.member_ref.clone(), reference.clone(), group.name.clone());
        }
    }
    membership
}

/// All groups currently holding `member`.
pub fn holders_of(membership: &Membership, member: &ChannelMemberRefDto) -> Vec<GroupRef> {
    membership.get(member).map(|groups| groups.iter().map(|(group, _)| group.clone()).collect()).unwrap_or_default()
}

/// All groups currently holding `member`, ensuring `current` is included even if `membership` has not refreshed yet.
pub fn holders_with_current(
    membership: &Membership,
    member: &ChannelMemberRefDto,
    current: &GroupRef,
) -> Vec<GroupRef> {
    let mut holders = holders_of(membership, member);
    if !holders.contains(current) {
        holders.push(current.clone());
    }
    holders
}

/// Candidate group column label: first holder name, plus ` +n` when held by additional groups.
pub fn membership_cell_text(groups: &[(GroupRef, String)]) -> String {
    match groups {
        [] => "\u{2014}".to_string(),
        [(_, name)] => name.clone(),
        [(_, first), rest @ ..] => format!("{first} +{}", rest.len()),
    }
}

/// Every channel paired with all groups that hold it now, for the operations that move channels between groups.
pub fn with_current_groups<'a>(
    members: impl IntoIterator<Item = &'a ChannelMemberRefDto>,
    membership: &Membership,
) -> Vec<(ChannelMemberRefDto, Vec<GroupRef>)> {
    members.into_iter().map(|member| (member.clone(), holders_of(membership, member))).collect()
}

/// The single operation that puts all `members` into `target`; `None` when there is nothing to put.
pub fn add_members_op<'a>(
    target: &GroupRef,
    members: impl IntoIterator<Item = &'a ChannelMemberRefDto>,
    membership: &Membership,
) -> Option<DraftOp> {
    let members = with_current_groups(members, membership);
    (!members.is_empty()).then(|| DraftOp::AddMembers { group: target.clone(), members })
}

fn is_blocked_for_new_group(
    draft: &TargetFailoverOverridesDto,
    membership: &Membership,
    member: &ChannelMemberRefDto,
    reports: &[SelectorReportDto],
) -> bool {
    membership
        .get(member)
        .is_some_and(|groups| groups.iter().any(|(holder, _)| holds_dynamically(draft, holder, member, reports)))
}

/// Whether at least one channel in `members` can move into a new non-shared manual group.
pub fn has_new_group_member<'a>(
    draft: &TargetFailoverOverridesDto,
    members: impl IntoIterator<Item = &'a ChannelMemberRefDto>,
    membership: &Membership,
    reports: &[SelectorReportDto],
) -> bool {
    members.into_iter().any(|member| !is_blocked_for_new_group(draft, membership, member, reports))
}

/// Channels from `members` that may move into a new non-shared manual group, paired with their current holders.
/// Channels held dynamically by any manual group are excluded using `is_blocking_dynamic_holder` semantics for a new
/// non-shared group (which is distinct from all existing holders and never shared).
pub fn new_group_members<'a>(
    draft: &TargetFailoverOverridesDto,
    members: impl IntoIterator<Item = &'a ChannelMemberRefDto>,
    membership: &Membership,
    reports: &[SelectorReportDto],
) -> Vec<(ChannelMemberRefDto, Vec<GroupRef>)> {
    with_current_groups(
        members.into_iter().filter(|member| !is_blocked_for_new_group(draft, membership, member, reports)),
        membership,
    )
}

/// The single operation that creates a new manual group from `members`, excluding channels blocked by a dynamic
/// holder; `None` when no movable channel remains.
pub fn new_group_from_selection_op<'a>(
    draft: &TargetFailoverOverridesDto,
    name: String,
    members: impl IntoIterator<Item = &'a ChannelMemberRefDto>,
    membership: &Membership,
    reports: &[SelectorReportDto],
    id_suffix: String,
) -> Option<DraftOp> {
    let members = new_group_members(draft, members, membership, reports);
    (!members.is_empty()).then_some(DraftOp::NewGroupFromSelection { name, members, id_suffix })
}

/// Fallback search text to apply after an identity lookup resolves, or `None` when the preselect already supplied a
/// query, the user edited the search while the lookup was in flight, or the catalog entry has no title.
pub fn focus_fallback_search_seed(
    channel: &ChannelPreselect,
    found: &CandidateDto,
    search_at_dispatch: u64,
    search_now: u64,
) -> Option<String> {
    if search_now != search_at_dispatch || !channel.query().is_empty() {
        return None;
    }
    let seeded = focus_search_seed(channel, Some(found));
    (!seeded.is_empty()).then_some(seeded)
}

/// Whether the per-row add/move button is allowed for `member` into `target`.
/// Disallowed when `target` already holds `member` or any removable holder holds it via a dynamic selector.
pub fn can_add_candidate_row(
    draft: &TargetFailoverOverridesDto,
    holders: &[(GroupRef, String)],
    target: &GroupRef,
    member: &ChannelMemberRefDto,
    reports: &[SelectorReportDto],
) -> bool {
    !holders
        .iter()
        .any(|(group, _)| group == target || is_blocking_dynamic_holder(draft, group, target, member, reports))
}

/// Number of pages of `total` matches.
pub fn page_count(total: usize, page_size: u16) -> u32 {
    let size = usize::from(page_size.max(1));
    u32::try_from(total.div_ceil(size)).unwrap_or(u32::MAX).max(1)
}

const fn filter_id(filter: FailoverCandidateFilter) -> &'static str {
    match filter {
        FailoverCandidateFilter::All => "all",
        FailoverCandidateFilter::Ungrouped => "ungrouped",
        FailoverCandidateFilter::Grouped => "grouped",
        FailoverCandidateFilter::Excluded => "excluded",
    }
}

fn group_option_id(group: &GroupRef) -> String {
    match group {
        GroupRef::Auto(key) => format!("auto:{key}"),
        GroupRef::Manual(key) => format!("manual:{key}"),
    }
}

fn filter_from_id(id: &str) -> Option<FailoverCandidateFilter> {
    [
        FailoverCandidateFilter::Ungrouped,
        FailoverCandidateFilter::Grouped,
        FailoverCandidateFilter::Excluded,
        FailoverCandidateFilter::All,
    ]
    .into_iter()
    .find(|filter| filter_id(*filter) == id)
}

const fn filter_label_key(filter: FailoverCandidateFilter) -> &'static str {
    match filter {
        FailoverCandidateFilter::All => "LABEL.ALL",
        FailoverCandidateFilter::Ungrouped => "LABEL.FAILOVER_GROUPS_FILTER_UNGROUPED",
        FailoverCandidateFilter::Grouped => "LABEL.FAILOVER_GROUPS_FILTER_GROUPED",
        FailoverCandidateFilter::Excluded => "LABEL.FAILOVER_GROUPS_FILTER_EXCLUDED",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FetchStatus {
    Loading,
    Ready,
    /// No playlist update has published the channel catalog yet.
    NoCatalog,
    Failed,
}

#[derive(Debug, Clone, PartialEq)]
struct CandidateRow {
    candidate: CandidateDto,
    groups: Vec<(GroupRef, String)>,
    excluded: bool,
    selected: bool,
    pinned: bool,
}

fn build_candidate_rows(
    pinned: Option<&CandidateDto>,
    page: Option<&CandidatePageDto>,
    membership: &Membership,
    excluded: &[ChannelMemberRefDto],
    selection: &Selection,
) -> Vec<Rc<CandidateRow>> {
    let page_items = page.map(|found| found.items.as_slice()).unwrap_or(&[]);
    merge_pinned_candidates(pinned, page_items)
        .into_iter()
        .map(|(candidate, is_pinned)| {
            Rc::new(CandidateRow {
                groups: membership.get(&candidate.member_ref).cloned().unwrap_or_default(),
                excluded: excluded.contains(&candidate.member_ref),
                selected: selection.contains_key(&candidate.member_ref),
                candidate: candidate.clone(),
                pinned: is_pinned,
            })
        })
        .collect()
}

type Selection = HashMap<ChannelMemberRefDto, CandidateDto>;

#[derive(Properties, PartialEq)]
pub struct CandidatePanelProps {
    pub target: String,
    /// Changes whenever the stored section changes, so the persisted group of every channel is read again.
    pub reload_key: Option<String>,
    pub selected_group: Option<GroupRef>,
    pub selected_group_name: Option<String>,
    /// Groups to choose the target group from.
    pub groups: Rc<Vec<GroupRow>>,
    pub on_select_group: Callback<GroupRef>,
    pub membership: Rc<Membership>,
    pub draft: Rc<TargetFailoverOverridesDto>,
    pub selector_reports: Option<Rc<Vec<SelectorReportDto>>>,
    pub excluded: Rc<Vec<ChannelMemberRefDto>>,
    pub read_only: bool,
    pub on_op: Callback<DraftOp>,
    /// A channel to look at: seeds the search, lifts the filter and ticks the channel once it is listed.
    #[prop_or_default]
    pub focus: Option<Rc<NumberedChannel>>,
}

#[component]
pub fn CandidatePanel(props: &CandidatePanelProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let query = use_state(String::new);
    let regex = use_state(|| false);
    let search_value = use_state(|| None::<String>);
    let last_applied_focus = use_mut_ref(|| None::<u32>);
    let pinned = use_state(|| None::<CandidateDto>);
    let focus_generation = use_mut_ref(|| 0_u64);
    let search_generation = use_mut_ref(|| 0_u64);
    let filter = use_state(|| FailoverCandidateFilter::Ungrouped);
    let page = use_state(|| 1_u32);
    let page_size = use_state(|| DEFAULT_PAGE_SIZE);
    let result = use_state(|| None::<Rc<CandidatePageDto>>);
    let status = use_state(|| FetchStatus::Loading);
    let selection = use_state(Selection::new);
    let selection_latest = use_mut_ref(Selection::new);
    *selection_latest.borrow_mut() = (*selection).clone();
    let show_name_dialog = use_state(|| false);
    let generation = use_mut_ref(|| 0_u64);
    let columns = use_memo((), |()| CandidateColumn::columns());
    let membership = props.membership.clone();

    {
        let result = result.clone();
        let status = status.clone();
        let generation = generation.clone();
        let services = services.clone();
        let translate = translate.clone();
        use_effect_with(
            (props.target.clone(), (*query).clone(), *regex, *filter, *page, *page_size, props.reload_key.clone()),
            move |(target, query, regex, filter, page, page_size, _)| {
                let ticket = {
                    let mut current = generation.borrow_mut();
                    *current += 1;
                    *current
                };
                status.set(FetchStatus::Loading);
                let (target, query, regex, filter, page, page_size) =
                    (target.clone(), query.clone(), *regex, *filter, *page, *page_size);
                spawn_local(async move {
                    let offset = usize::try_from(page.saturating_sub(1)).unwrap_or(0) * usize::from(page_size);
                    let outcome = FailoverService::search_candidates(
                        &target,
                        &query,
                        regex,
                        filter,
                        offset,
                        usize::from(page_size),
                        None,
                    )
                    .await;
                    if *generation.borrow() != ticket {
                        return;
                    }
                    match outcome {
                        Ok(found) => {
                            result.set(Some(Rc::new(found)));
                            status.set(FetchStatus::Ready);
                        }
                        Err(crate::error::Error::Conflict(_)) => {
                            result.set(None);
                            status.set(FetchStatus::NoCatalog);
                        }
                        Err(err) => {
                            services
                                .toastr
                                .error(format!("{}: {err}", translate.t("MESSAGES.FAILOVER_GROUPS_CANDIDATES_FAILED")));
                            status.set(FetchStatus::Failed);
                        }
                    }
                });
                || ()
            },
        );
    }

    {
        // Declared before the focus effect: a target change discards a pending focus lookup of the previous target
        // and the channels picked there, then the focus effect may start a lookup for the new target.
        let selection = selection.clone();
        let pinned = pinned.clone();
        let focus_generation = focus_generation.clone();
        use_effect_with(props.target.clone(), move |_| {
            *focus_generation.borrow_mut() += 1;
            pinned.set(None);
            selection.set(Selection::new());
            || ()
        });
    }

    {
        let query = query.clone();
        let regex = regex.clone();
        let search_value = search_value.clone();
        let filter = filter.clone();
        let page = page.clone();
        let selection = selection.clone();
        let selection_latest = selection_latest.clone();
        let pinned = pinned.clone();
        let last_applied_focus = last_applied_focus.clone();
        let focus_generation = focus_generation.clone();
        let search_generation = search_generation.clone();
        let services = services.clone();
        let translate = translate.clone();
        use_effect_with((props.target.clone(), props.focus.clone()), move |(target, focus)| {
            if let Some(channel) = take_channel_focus(&mut last_applied_focus.borrow_mut(), focus.as_deref()).cloned() {
                let ticket = {
                    let mut current = focus_generation.borrow_mut();
                    *current += 1;
                    *current
                };
                let search_ticket = *search_generation.borrow();
                let seed = focus_search_seed(&channel, None);
                pinned.set(None);
                search_value.set(Some(seed.clone()));
                query.set(seed);
                regex.set(false);
                filter.set(FailoverCandidateFilter::All);
                page.set(1);

                let target = target.clone();
                let focus_generation = focus_generation.clone();
                let search_generation = search_generation.clone();
                let pinned = pinned.clone();
                let selection = selection.clone();
                let selection_latest = selection_latest.clone();
                let search_value = search_value.clone();
                let query = query.clone();
                let services = services.clone();
                let translate = translate.clone();
                spawn_local(async move {
                    let outcome = FailoverService::search_candidates(
                        &target,
                        "",
                        false,
                        FailoverCandidateFilter::All,
                        0,
                        1,
                        Some((&channel.member_ref.input, &channel.member_ref.stream_id)),
                    )
                    .await;
                    if *focus_generation.borrow() != ticket {
                        return;
                    }
                    match outcome {
                        Ok(found) => match resolve_focus_lookup(found, &channel.member_ref) {
                            FocusLookupOutcome::Found(candidate) => {
                                if let Some(seeded) = focus_fallback_search_seed(
                                    &channel,
                                    &candidate,
                                    search_ticket,
                                    *search_generation.borrow(),
                                ) {
                                    search_value.set(Some(seeded.clone()));
                                    query.set(seeded);
                                }
                                pinned.set(Some(candidate.clone()));
                                let mut next = selection_latest.borrow().clone();
                                next.insert(candidate.member_ref.clone(), candidate);
                                selection.set(next);
                            }
                            FocusLookupOutcome::NotInCatalog => {
                                pinned.set(None);
                                services.toastr.warning(translate.t("MESSAGES.FAILOVER_GROUPS_CHANNEL_NOT_IN_CATALOG"));
                            }
                        },
                        Err(crate::error::Error::Conflict(_)) => {
                            pinned.set(None);
                        }
                        Err(err) => {
                            pinned.set(None);
                            services
                                .toastr
                                .error(format!("{}: {err}", translate.t("MESSAGES.FAILOVER_GROUPS_CANDIDATES_FAILED")));
                        }
                    }
                });
            }
            || ()
        });
    }

    let on_search = {
        let query = query.clone();
        let regex = regex.clone();
        let page = page.clone();
        let search_value = search_value.clone();
        let search_generation = search_generation.clone();
        Callback::from(move |request: SearchRequest| {
            *search_generation.borrow_mut() += 1;
            let (text, is_regex) = match request {
                SearchRequest::Clear => (String::new(), false),
                SearchRequest::Text(text, _) => (text.trim().to_string(), false),
                SearchRequest::Regexp(pattern, _) => (pattern, true),
            };
            search_value.set(None);
            query.set(text);
            regex.set(is_regex);
            page.set(1);
        })
    };

    let on_filter = {
        let filter = filter.clone();
        let page = page.clone();
        Callback::from(move |selected: Rc<Vec<String>>| {
            if let Some(next) = selected.first().and_then(|id| filter_from_id(id)) {
                filter.set(next);
                page.set(1);
            }
        })
    };

    let toggle = {
        let selection = selection.clone();
        Callback::from(move |candidate: CandidateDto| {
            let mut next = (*selection).clone();
            if next.remove(&candidate.member_ref).is_none() {
                next.insert(candidate.member_ref.clone(), candidate);
            }
            selection.set(next);
        })
    };

    let add_one = {
        let on_op = props.on_op.clone();
        let target_group = props.selected_group.clone();
        Callback::from(move |(candidate, current): (CandidateDto, Vec<GroupRef>)| {
            if let Some(group) = target_group.as_ref() {
                on_op
                    .emit(DraftOp::AddMembers { group: group.clone(), members: vec![(candidate.member_ref, current)] });
            }
        })
    };

    let add_selected = {
        let on_op = props.on_op.clone();
        let target_group = props.selected_group.clone();
        let selection = selection.clone();
        let membership = membership.clone();
        Callback::from(move |_: String| {
            if let Some(op) =
                target_group.as_ref().and_then(|group| add_members_op(group, selection.keys(), &membership))
            {
                on_op.emit(op);
                selection.set(Selection::new());
            }
        })
    };

    let new_group = {
        let on_op = props.on_op.clone();
        let selection = selection.clone();
        let membership = membership.clone();
        let draft = props.draft.clone();
        let selector_reports = props.selector_reports.clone();
        let show_name_dialog = show_name_dialog.clone();
        Callback::from(move |name: String| {
            let reports = selector_reports.as_deref().map_or(&[][..], Vec::as_slice);
            if let Some(op) =
                new_group_from_selection_op(&draft, name, selection.keys(), &membership, reports, random_id_suffix())
            {
                on_op.emit(op);
                selection.set(Selection::new());
            }
            show_name_dialog.set(false);
        })
    };

    let rows: Rc<Vec<Rc<CandidateRow>>> =
        Rc::new(build_candidate_rows((*pinned).as_ref(), result.as_deref(), &membership, &props.excluded, &selection));

    let group_name = props.selected_group_name.clone().unwrap_or_default();
    let can_add = !props.read_only && props.selected_group.is_some();
    let render_header_cell = make_translated_header_callback(translate.clone(), |index| {
        CandidateColumn::from_index(index).map(CandidateColumn::header_label)
    });
    let render_data_cell = {
        let translate = translate.clone();
        let toggle = toggle.clone();
        let add_one = add_one.clone();
        let selected_group = props.selected_group.clone();
        let draft = props.draft.clone();
        let selector_reports = props.selector_reports.clone();
        let read_only = props.read_only;
        Callback::<(usize, usize, Rc<CandidateRow>), Html>::from(
            move |(_, col, row): (usize, usize, Rc<CandidateRow>)| {
                let candidate = &row.candidate;
                match CandidateColumn::from_index(col) {
                    Some(CandidateColumn::Select) if !read_only => {
                        let toggle = toggle.clone();
                        let candidate = candidate.clone();
                        html! {
                            <button type="button" class="tp__icon-button tp__failover-groups__candidate-select" aria-pressed={row.selected.to_string()}
                                aria-label={translate.t("LABEL.FAILOVER_GROUPS_COL_SELECT")}
                                onclick={Callback::from(move |_| toggle.emit(candidate.clone()))}>
                                <AppIcon name={if row.selected { "Checked" } else { "Unchecked" }}/>
                            </button>
                        }
                    }
                    Some(CandidateColumn::Input) => html! { candidate.member_ref.input.as_str() },
                    Some(CandidateColumn::Title) => html! {
                        <>
                            { &candidate.title }
                            if row.pinned {
                                { " " }
                                <Chip class={Some("active".to_string())} label={translate.t("LABEL.FAILOVER_GROUPS_REQUESTED_CHANNEL")}/>
                            }
                            if row.excluded {
                                <span class="tp__failover-groups__excluded-tag">{ translate.t("LABEL.FAILOVER_GROUPS_FILTER_EXCLUDED") }</span>
                            }
                        </>
                    },
                    Some(CandidateColumn::PlaylistGroup) => html! { candidate.playlist_group.as_str() },
                    Some(CandidateColumn::Membership) => {
                        let text = membership_cell_text(&row.groups);
                        if row.groups.len() > 1 {
                            let all_names =
                                row.groups.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>().join(", ");
                            html! { <span title={all_names}>{ text }</span> }
                        } else {
                            html! { { text } }
                        }
                    }
                    Some(CandidateColumn::Actions)
                        if !read_only
                            && selected_group.as_ref().is_some_and(|target| {
                                let reports = selector_reports.as_deref().map_or(&[][..], Vec::as_slice);
                                can_add_candidate_row(&draft, &row.groups, target, &candidate.member_ref, reports)
                            }) =>
                    {
                        let current: Vec<GroupRef> = row.groups.iter().map(|(group, _)| group.clone()).collect();
                        let candidate = candidate.clone();
                        let add_one = add_one.clone();
                        let key = if row.groups.is_empty() {
                            "LABEL.FAILOVER_GROUPS_ADD_TO_GROUP"
                        } else {
                            "LABEL.FAILOVER_GROUPS_MOVE_TO_GROUP"
                        };
                        let title = translate.t(key);
                        html! {
                            <IconButton class="tp__failover-groups__candidate-add" name="add" icon="Add" hint={title.clone()} aria_label={Some(title)}
                                onclick={Callback::from(move |_| add_one.emit((candidate.clone(), current.clone())))}/>
                        }
                    }
                    _ => html! {},
                }
            },
        )
    };

    let total = result.as_ref().map_or(0, |found| found.total);
    let total_pages = page_count(total, *page_size);
    let definition = Rc::new(TableDefinition::<CandidateRow> {
        table_id: "failover_groups.candidates".into(),
        columns: columns.clone(),
        row_key: Callback::from(|(_, row): (usize, Rc<CandidateRow>)| {
            format!("{}/{}", row.candidate.member_ref.input, row.candidate.member_ref.stream_id).into()
        }),
        items: if rows.is_empty() { None } else { Some(rows) },
        on_sort: Callback::noop(),
        render_header_cell,
        render_data_cell,
    });

    let options = Rc::new(
        [
            FailoverCandidateFilter::Ungrouped,
            FailoverCandidateFilter::Grouped,
            FailoverCandidateFilter::Excluded,
            FailoverCandidateFilter::All,
        ]
        .iter()
        .map(|filter| filter_id(*filter).to_string())
        .collect::<Vec<_>>(),
    );
    let labels = Rc::new(
        [
            FailoverCandidateFilter::Ungrouped,
            FailoverCandidateFilter::Grouped,
            FailoverCandidateFilter::Excluded,
            FailoverCandidateFilter::All,
        ]
        .iter()
        .map(|filter| translate.t(filter_label_key(*filter)))
        .collect::<Vec<_>>(),
    );

    let on_page_change = {
        let page = page.clone();
        Callback::from(move |next: u32| page.set(next))
    };
    let on_page_size_change = {
        let page_size = page_size.clone();
        let page = page.clone();
        Callback::from(move |size: u16| {
            page_size.set(size);
            page.set(1);
        })
    };
    let on_new_group_open = {
        let show_name_dialog = show_name_dialog.clone();
        Callback::from(move |_: String| show_name_dialog.set(true))
    };
    let on_name_cancel = {
        let show_name_dialog = show_name_dialog.clone();
        Callback::from(move |()| show_name_dialog.set(false))
    };
    let selected_count = selection.len();
    let reports = props.selector_reports.as_deref().map_or(&[][..], Vec::as_slice);
    // Dynamic rules decide membership only through the preview; wait for it before offering a new group.
    let preview_needed = props.draft.groups.iter().any(|group| group.members.iter().any(MemberSelectorDto::is_dynamic));
    let can_create_new_group = (!preview_needed || props.selector_reports.is_some())
        && has_new_group_member(&props.draft, selection.keys(), &membership, reports);

    let group_ids = Rc::new(
        props
            .groups
            .iter()
            .filter(|row| row.state != RowState::Dissolved)
            .map(|row| (group_option_id(&row.group), row))
            .collect::<Vec<_>>(),
    );
    let group_options = Rc::new(
        group_ids
            .iter()
            .map(|(id, row)| {
                DropDownOption::new(id, html! { row.name.as_str() }, props.selected_group.as_ref() == Some(&row.group))
            })
            .collect::<Vec<_>>(),
    );
    let on_group_select = {
        let on_select_group = props.on_select_group.clone();
        let groups = props.groups.clone();
        Callback::from(move |(_, selection): (String, DropDownSelection)| {
            let found =
                selection_first(&selection).and_then(|id| groups.iter().find(|row| group_option_id(&row.group) == id));
            if let Some(row) = found {
                on_select_group.emit(row.group.clone());
            }
        })
    };

    html! {
        <section class="tp__failover-groups__candidates" aria-label={translate.t("LABEL.FAILOVER_GROUPS_ADD_CHANNELS")}>
            <h3>{ translate.t("LABEL.FAILOVER_GROUPS_ADD_CHANNELS") }</h3>
            if !props.read_only {
                <div class="tp__failover-groups__candidates-target">
                    <span class="tp__failover-groups__candidates-target-label">
                        { translate.t("LABEL.FAILOVER_GROUPS_TARGET_GROUP") }
                    </span>
                    <Select name="failover_candidate_target_group" aria_label={Some(translate.t("LABEL.FAILOVER_GROUPS_TARGET_GROUP"))} multi_select={false} searchable={true}
                        popup_width={PopupMenuWidth::MatchAnchor} on_select={on_group_select} options={group_options}/>
                </div>
            }
            <div class="tp__failover-groups__candidates-toolbar">
                <Search min_length={1} value={(*search_value).clone()} onsearch={Some(on_search)}/>
                <RadioButtonGroup multi_select={false} none_allowed={false} wrap={true} options={options}
                    labels={Some(labels)} selected={Rc::new(vec![filter_id(*filter).to_string()])} on_select={on_filter}/>
                if !props.read_only {
                    <span class="tp__failover-groups__selection-count">
                        { translate.t("LABEL.FAILOVER_GROUPS_SELECTED").replace("{count}", &selected_count.to_string()) }
                    </span>
                    <TextButton name="add_selected" icon="Add"
                        title={translate.t("LABEL.FAILOVER_GROUPS_ADD_SELECTED").replace("{group}", &group_name)}
                        disabled={!can_add || selected_count == 0} onclick={add_selected}/>
                    <TextButton name="new_group" icon="Group"
                        title={translate.t("LABEL.FAILOVER_GROUPS_NEW_FROM_SELECTION")}
                        disabled={!can_create_new_group} onclick={on_new_group_open}/>
                }
            </div>
            {
                match *status {
                    FetchStatus::NoCatalog => html! {
                        <p class="tp__failover-groups__notice" role="status">{ translate.t("MESSAGES.FAILOVER_GROUPS_NO_CATALOG") }</p>
                    },
                    FetchStatus::Failed => html! {
                        <p class="tp__failover-groups__notice" role="alert">{ translate.t("MESSAGES.FAILOVER_GROUPS_CANDIDATES_FAILED") }</p>
                    },
                    FetchStatus::Loading | FetchStatus::Ready => html! {
                        <PagedTable<CandidateRow>
                            definition={definition}
                            page={*page}
                            page_size={*page_size}
                            total_items={total as u64}
                            total_pages={total_pages}
                            has_prev={*page > 1}
                            has_next={*page < total_pages}
                            on_page_change={on_page_change}
                            on_page_size_change={on_page_size_change}/>
                    },
                }
            }
            if *show_name_dialog {
                <NameDialog title={translate.t("LABEL.FAILOVER_GROUPS_NEW_FROM_SELECTION")} on_submit={new_group}
                    on_cancel={on_name_cancel}/>
            }
        </section>
    }
}
