use super::*;
use crate::app::components::failover_groups::{
    candidate_panel::{
        add_members_op, can_add_candidate_row, focus_fallback_search_seed, has_new_group_member, membership_cell_text,
        membership_of, new_group_from_selection_op, new_group_members, page_count, with_current_groups, Membership,
    },
    diagnostics_panel::{group_ref_for_key, holders, problem_total, selector_report_group_ref},
    dialogs::{can_save_rule, rule_regex_error},
    group_detail::{meta_of, policy_of, FailoverGroupMeta},
    group_list::{origin_chip_class, origin_label_key, visible_rows, GroupFilter, GroupRow, RowState},
    member_table::{is_dynamic_member, member_action_op, member_reorder_disabled, member_rows, MemberAction},
    navigation::ChannelPreselect,
    selector_table::{rule_action_op, rule_editable, rule_status, RuleAction, RuleStatus, SelectorKind},
};
use shared::model::{
    AutoGroupOverrideDto, ChannelMemberRefDto, FailoverGroupDto, FailoverGroupListDto, FailoverGroupMemberDto,
    FailoverGroupOrigin, FailoverGroupPolicy, FailoverOverrideDiagnosticsDto, FailoverTargetState,
    InactiveManualGroupDto, ManualFailoverGroupDto, MemberHealthDto, MemberSelectorDto, ScoreBreakdown, SearchRequest,
    SelectorReportDto, SelectorStatus, TargetFailoverOverridesDto, UnresolvedRefDto, VirtualId,
};

fn member(input: &str, stream_id: &str) -> ChannelMemberRefDto {
    ChannelMemberRefDto { input: input.to_string(), stream_id: stream_id.to_string() }
}

fn status(name: &str, file: Option<&str>, state: FailoverTargetState) -> FailoverGroupTargetStatusDto {
    FailoverGroupTargetStatusDto {
        name: name.to_string(),
        etag: None,
        applied_etag: None,
        file: file.map(str::to_string),
        findings: Vec::new(),
        group_count: 0,
        problem_count: 0,
        state,
    }
}

fn dto_member(input: &str, stream_id: &str) -> FailoverGroupMemberDto {
    FailoverGroupMemberDto {
        member_vid: Some(VirtualId::new(1)),
        member_ref: member(input, stream_id),
        title: format!("{input} {stream_id}"),
        input_name: input.to_string(),
        provider_id: 1,
        has_archive: false,
        group: None,
    }
}

fn dto_group(key: &str, origin: FailoverGroupOrigin, members: &[FailoverGroupMemberDto]) -> FailoverGroupDto {
    FailoverGroupDto {
        group_vid: Some(VirtualId::new(7)),
        key: key.to_string(),
        origin,
        policy: FailoverGroupPolicy::Auto,
        name: key.to_uppercase(),
        logo: None,
        epg_channel_id: None,
        playlist_group: None,
        members: members.to_vec(),
        unresolved: Vec::new(),
    }
}

fn row(name: &str, origin: FailoverGroupOrigin, state: RowState, problem: bool) -> GroupRow {
    GroupRow {
        group: if origin == FailoverGroupOrigin::Manual {
            GroupRef::Manual(name.to_string())
        } else {
            GroupRef::Auto(name.to_string())
        },
        name: name.to_string(),
        origin,
        member_count: 2,
        state,
        problem,
        display_stale: false,
    }
}

#[test]
fn save_status_ranks_file_error_before_unsaved_before_apply_pending() {
    assert_eq!(save_status(true, true, Some("a"), Some("b")), SaveStatus::FileError);
    assert_eq!(save_status(false, true, Some("a"), Some("b")), SaveStatus::Unsaved);
    assert_eq!(save_status(false, false, Some("a"), Some("b")), SaveStatus::ApplyPending);
    assert_eq!(save_status(false, false, Some("a"), None), SaveStatus::ApplyPending);
    assert_eq!(save_status(false, false, None, Some("b")), SaveStatus::ApplyPending);
    assert_eq!(save_status(false, false, Some("a"), Some("a")), SaveStatus::Applied);
    assert_eq!(save_status(false, false, None, None), SaveStatus::Applied);
}

#[test]
fn every_status_has_its_own_label_key() {
    let keys: Vec<&str> = [SaveStatus::FileError, SaveStatus::Unsaved, SaveStatus::ApplyPending, SaveStatus::Applied]
        .into_iter()
        .map(status_label_key)
        .collect();
    let mut unique = keys.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), keys.len());
    assert_eq!(status_chip_class(SaveStatus::Applied), "active");
    assert_eq!(status_chip_class(SaveStatus::FileError), "inactive");
}

#[test]
fn shared_file_needs_a_second_section_in_the_same_file() {
    let targets = vec![
        status("main", Some("failover.yml"), FailoverTargetState::Enabled),
        status("kids", Some("failover.yml"), FailoverTargetState::Enabled),
        status("sport", Some("failover.d/sport.yml"), FailoverTargetState::Enabled),
        status("new", None, FailoverTargetState::Enabled),
    ];
    assert!(file_is_shared(&targets, "main"));
    assert!(file_is_shared(&targets, "kids"));
    assert!(!file_is_shared(&targets, "sport"));
    assert!(!file_is_shared(&targets, "new"));
    assert!(!file_is_shared(&targets, "unknown"));
}

#[test]
fn orphan_and_disabled_sections_are_not_editable_targets() {
    let targets = FailoverGroupTargetsDto {
        targets: vec![
            status("main", None, FailoverTargetState::Enabled),
            status("gone", Some("f.yml"), FailoverTargetState::Orphan),
            status("plain", Some("f.yml"), FailoverTargetState::Disabled),
        ],
        ..Default::default()
    };
    assert_eq!(editable_targets(&targets), vec!["main".to_string()]);
    let orphans = sections_in_state(&targets, FailoverTargetState::Orphan);
    assert_eq!(orphans.len(), 1);
    assert_eq!(orphans[0].name, "gone");
    let disabled = sections_in_state(&targets, FailoverTargetState::Disabled);
    assert_eq!(disabled.len(), 1);
    assert_eq!(disabled[0].name, "plain");
}

#[test]
fn display_stale_marks_header_and_rows() {
    assert!(!has_display_stale(None));
    let mut list = FailoverGroupListDto {
        groups: vec![
            dto_group("rtl|rtl.de", FailoverGroupOrigin::Auto, &[]),
            dto_group("g1", FailoverGroupOrigin::Manual, &[]),
        ],
        ..Default::default()
    };
    assert!(!has_display_stale(Some(&list)));
    assert!(build_rows(Some(&list), &TargetFailoverOverridesDto::new("t")).iter().all(|row| !row.display_stale));
    list.display_stale = vec!["g1".to_string()];
    assert!(has_display_stale(Some(&list)));
    let rows = build_rows(Some(&list), &TargetFailoverOverridesDto::new("t"));
    let flags: Vec<(&str, bool)> = rows.iter().map(|row| (row.name.as_str(), row.display_stale)).collect();
    assert_eq!(flags, vec![("RTL|RTL.DE", false), ("G1", true)]);
}

#[test]
fn origin_helpers_cover_every_origin() {
    assert_eq!(origin_chip_class(FailoverGroupOrigin::Auto), "tp__failover-groups__origin--auto");
    assert_eq!(origin_chip_class(FailoverGroupOrigin::AutoEdited), "tp__failover-groups__origin--edited");
    assert_eq!(origin_chip_class(FailoverGroupOrigin::Manual), "tp__failover-groups__origin--manual");
    assert_eq!(origin_label_key(FailoverGroupOrigin::AutoEdited), "LABEL.FAILOVER_GROUPS_ORIGIN_EDITED");
}

#[test]
fn filters_select_rows_by_origin_state_and_problem() {
    let auto = row("zdf", FailoverGroupOrigin::Auto, RowState::Active, false);
    let edited = row("rtl", FailoverGroupOrigin::AutoEdited, RowState::Active, true);
    let manual = row("sport", FailoverGroupOrigin::Manual, RowState::Active, false);
    let inactive = row("lonely", FailoverGroupOrigin::Manual, RowState::Inactive, true);
    let dissolved = row("arte", FailoverGroupOrigin::AutoEdited, RowState::Dissolved, false);
    let rows = vec![auto, edited, manual, inactive, dissolved];
    let names =
        |filter| visible_rows(&rows, filter, &SearchRequest::Clear).iter().map(|r| r.name.clone()).collect::<Vec<_>>();

    assert_eq!(names(GroupFilter::All), ["zdf", "rtl", "sport", "lonely"]);
    assert_eq!(names(GroupFilter::Auto), ["zdf"]);
    assert_eq!(names(GroupFilter::Edited), ["rtl"]);
    assert_eq!(names(GroupFilter::Manual), ["sport", "lonely"]);
    assert_eq!(names(GroupFilter::Dissolved), ["arte"]);
    assert_eq!(names(GroupFilter::Problems), ["rtl", "lonely"]);
    assert_eq!(visible_rows(&rows, GroupFilter::All, &SearchRequest::Text(" SP ".to_string(), None)).len(), 1);
    assert_eq!(visible_rows(&rows, GroupFilter::All, &SearchRequest::Regexp("^(zdf|rtl)$".to_string(), None)).len(), 2);
    assert_eq!(visible_rows(&rows, GroupFilter::All, &SearchRequest::Regexp("(".to_string(), None)).len(), 0);
    assert!(GroupFilter::ALL.iter().all(|filter| GroupFilter::from_id(filter.id()) == Some(*filter)));
    assert_eq!(GroupFilter::from_id("nope"), None);
}

#[test]
fn rows_list_groups_then_inactive_manual_groups_then_dissolved_keys() {
    let mut draft = TargetFailoverOverridesDto::new("T");
    draft.groups.push(ManualFailoverGroupDto {
        id: "solo".to_string(),
        name: "Solo channel".to_string(),
        ..Default::default()
    });
    let mut broken = dto_group("rtl", FailoverGroupOrigin::AutoEdited, &[dto_member("a", "1"), dto_member("b", "2")]);
    broken.unresolved.push(member("a", "gone"));
    let preview = FailoverGroupListDto {
        groups: vec![dto_group("zdf", FailoverGroupOrigin::Auto, &[dto_member("a", "3")]), broken],
        diagnostics: FailoverOverrideDiagnosticsDto {
            inactive_manual_groups: vec![InactiveManualGroupDto { id: "solo".to_string(), resolved: 1 }],
            dissolved: vec!["arte".to_string()],
            ..Default::default()
        },
        ..Default::default()
    };

    let rows = build_rows(Some(&preview), &draft);
    assert_eq!(rows.len(), 4);
    assert_eq!((rows[0].name.as_str(), rows[0].problem, rows[0].member_count), ("ZDF", false, 1));
    assert!(rows[1].problem, "unresolved references mark the group");
    assert_eq!(
        (rows[2].group.clone(), rows[2].name.as_str(), rows[2].state),
        (GroupRef::Manual("solo".into()), "Solo channel", RowState::Inactive)
    );
    assert_eq!((rows[3].group.clone(), rows[3].state), (GroupRef::Auto("arte".into()), RowState::Dissolved));
    assert_eq!(build_rows(None, &draft).len(), 0);
}

#[test]
fn member_actions_become_draft_operations() {
    let refs = vec![member("p", "1"), member("p", "2"), member("p", "3")];
    let group = GroupRef::Auto("zdf".to_string());
    let mut membership = Membership::new();
    membership.insert(
        member("p", "2"),
        vec![(GroupRef::Manual("s1".to_string()), "S1".to_string()), (group.clone(), "ZDF".to_string())],
    );

    assert_eq!(
        member_action_op(&group, &refs, 1, MemberAction::Up, &membership),
        Some(DraftOp::Reorder { group: group.clone(), from: 1, to: 0, current: refs.clone() })
    );
    assert_eq!(member_action_op(&group, &refs, 0, MemberAction::Up, &membership), None);
    assert_eq!(
        member_action_op(&group, &refs, 1, MemberAction::Down, &membership),
        Some(DraftOp::Reorder { group: group.clone(), from: 1, to: 2, current: refs.clone() })
    );
    assert_eq!(member_action_op(&group, &refs, 2, MemberAction::Down, &membership), None);
    assert_eq!(
        member_action_op(&group, &refs, 2, MemberAction::First, &membership),
        Some(DraftOp::MoveFirst { group: group.clone(), index: 2, current: refs.clone() })
    );
    assert_eq!(member_action_op(&group, &refs, 0, MemberAction::First, &membership), None);
    assert_eq!(
        member_action_op(&group, &refs, 1, MemberAction::Last, &membership),
        Some(DraftOp::Reorder { group: group.clone(), from: 1, to: 2, current: refs.clone() })
    );
    assert_eq!(member_action_op(&group, &refs, 2, MemberAction::Last, &membership), None);
    assert_eq!(
        member_action_op(&group, &refs, 0, MemberAction::MoveTo(2), &membership),
        Some(DraftOp::Reorder { group: group.clone(), from: 0, to: 2, current: refs.clone() })
    );
    assert_eq!(member_action_op(&group, &refs, 0, MemberAction::MoveTo(0), &membership), None);
    assert_eq!(member_action_op(&group, &refs, 0, MemberAction::MoveTo(9), &membership), None);
    assert_eq!(
        member_action_op(&group, &refs, 1, MemberAction::Remove, &membership),
        Some(DraftOp::RemoveMember { group: group.clone(), member: member("p", "2") })
    );
    assert_eq!(
        member_action_op(&group, &refs, 1, MemberAction::Exclude, &membership),
        Some(DraftOp::ExcludeMember {
            groups: vec![GroupRef::Manual("s1".to_string()), group.clone()],
            member: member("p", "2"),
        })
    );
    assert_eq!(member_action_op(&group, &refs, 5, MemberAction::Remove, &membership), None);
}

#[test]
fn rule_move_last_becomes_reorder_to_end() {
    assert_eq!(
        rule_action_op("sport", 3, 0, RuleAction::Last),
        Some(DraftOp::ReorderSelectors { group: "sport".to_string(), from: 0, to: 2 })
    );
    assert_eq!(rule_action_op("sport", 3, 2, RuleAction::Last), None);
    assert_eq!(rule_action_op("sport", 1, 0, RuleAction::Last), None);
}

#[test]
fn member_rows_pair_health_by_reference() {
    let members = vec![dto_member("a", "1"), dto_member("b", "2")];
    let health = FailoverGroupHealthDto {
        members: vec![MemberHealthDto {
            member_vid: VirtualId::new(2),
            member_ref: member("b", "2"),
            title: "b 2".to_string(),
            rank: 1,
            qos_24h: Some(90),
            qos_7d: None,
            confidence: None,
            failure_streak: 0,
            resolution: None,
            picture_size: None,
            fps: None,
            codec: None,
            bitrate_kbps: Some(3000),
            circuit: "closed".to_string(),
            circuit_remaining_secs: None,
            input_circuit: "closed".to_string(),
            slots_used: 1,
            slots_max: 2,
            score: ScoreBreakdown::default(),
        }],
        ..Default::default()
    };
    let rows = member_rows(&members, Some(&health));
    assert!(rows[0].health.is_none());
    assert_eq!(rows[1].health.as_ref().map(|h| h.rank), Some(1));
    assert_eq!(rows[1].index, 1);
    assert!(member_rows(&members, None).iter().all(|row| row.health.is_none()));
}

#[test]
fn selected_candidates_become_one_operation_with_all_current_holders() {
    let target = GroupRef::Manual("sport".to_string());
    let s1 = GroupRef::Manual("s1".to_string());
    let s2 = GroupRef::Manual("s2".to_string());
    let (free, held) = (member("p", "1"), member("p", "2"));
    let mut membership = Membership::new();
    membership.insert(held.clone(), vec![(s1.clone(), "S1".to_string()), (s2.clone(), "S2".to_string())]);

    assert_eq!(
        with_current_groups([&free, &held], &membership),
        vec![(free.clone(), Vec::new()), (held.clone(), vec![s1.clone(), s2.clone()])]
    );
    assert_eq!(
        add_members_op(&target, [&free, &held], &membership),
        Some(DraftOp::AddMembers {
            group: target.clone(),
            members: vec![(free.clone(), Vec::new()), (held.clone(), vec![s1, s2])],
        })
    );
    assert_eq!(add_members_op(&target, [], &membership), None);
}

#[test]
fn pages_round_up_and_never_drop_below_one() {
    assert_eq!(page_count(0, 100), 1);
    assert_eq!(page_count(100, 100), 1);
    assert_eq!(page_count(101, 100), 2);
    assert_eq!(page_count(250, 50), 5);
    assert_eq!(page_count(5, 0), 5);
}

#[test]
fn membership_maps_every_resolved_member_to_its_groups() {
    let preview = FailoverGroupListDto {
        groups: vec![
            dto_group("zdf", FailoverGroupOrigin::Auto, &[dto_member("a", "1"), dto_member("b", "2")]),
            dto_group("sport", FailoverGroupOrigin::Manual, &[dto_member("c", "3")]),
            dto_group("news", FailoverGroupOrigin::Manual, &[dto_member("c", "3")]),
        ],
        ..Default::default()
    };
    let mut draft = TargetFailoverOverridesDto::new("T");
    draft.groups.push(ManualFailoverGroupDto {
        id: "sport".to_string(),
        name: "SPORT".to_string(),
        members: vec![MemberSelectorDto { name: Some("Sport".to_string()), ..Default::default() }],
        ..Default::default()
    });
    draft.groups.push(ManualFailoverGroupDto {
        id: "news".to_string(),
        name: "NEWS".to_string(),
        members: vec![MemberSelectorDto { name: Some("News".to_string()), ..Default::default() }],
        ..Default::default()
    });
    let membership = membership_of(Some(&preview), &draft);
    assert_eq!(membership.len(), 3);
    assert_eq!(membership[&member("b", "2")], vec![(GroupRef::Auto("zdf".to_string()), "ZDF".to_string())]);
    assert_eq!(
        membership[&member("c", "3")],
        vec![
            (GroupRef::Manual("sport".to_string()), "SPORT".to_string()),
            (GroupRef::Manual("news".to_string()), "NEWS".to_string()),
        ]
    );
    assert!(!membership.contains_key(&member("x", "9")));
    assert!(membership_of(None, &TargetFailoverOverridesDto::new("T")).is_empty());
}

#[test]
fn membership_sees_members_of_manual_groups_the_preview_does_not_list() {
    let mut draft = TargetFailoverOverridesDto::new("T");
    draft.groups.push(ManualFailoverGroupDto {
        id: "inactive".to_string(),
        name: "Too small".to_string(),
        members: vec![member("a", "1").into()],
        ..Default::default()
    });
    let membership = membership_of(Some(&FailoverGroupListDto::default()), &draft);
    assert_eq!(
        membership[&member("a", "1")],
        vec![(GroupRef::Manual("inactive".to_string()), "Too small".to_string())]
    );
    assert_eq!(membership_of(None, &draft).len(), 1, "the draft alone is enough");
}

#[test]
fn membership_collects_draft_and_preview_holders_without_duplicates() {
    let preview = FailoverGroupListDto {
        groups: vec![dto_group("zdf", FailoverGroupOrigin::Auto, &[dto_member("a", "1"), dto_member("b", "2")])],
        ..Default::default()
    };
    let mut draft = TargetFailoverOverridesDto::new("T");
    draft.groups.push(ManualFailoverGroupDto {
        id: "sport".to_string(),
        name: "Sport".to_string(),
        members: vec![member("a", "1").into(), member("c", "3").into()],
        ..Default::default()
    });
    draft.auto_overrides.push(AutoGroupOverrideDto {
        auto_key: "zdf".to_string(),
        add: vec![member("c", "3"), member("d", "4")],
        ..Default::default()
    });
    draft.auto_overrides.push(AutoGroupOverrideDto {
        auto_key: "new".to_string(),
        name: Some("New name".to_string()),
        add: vec![member("e", "5")],
        ..Default::default()
    });
    let membership = membership_of(Some(&preview), &draft);
    assert_eq!(membership[&member("a", "1")][0].0, GroupRef::Manual("sport".to_string()));
    assert_eq!(membership[&member("b", "2")], vec![(GroupRef::Auto("zdf".to_string()), "ZDF".to_string())]);
    assert_eq!(
        membership[&member("c", "3")],
        vec![
            (GroupRef::Manual("sport".to_string()), "Sport".to_string()),
            (GroupRef::Auto("zdf".to_string()), "ZDF".to_string()),
        ]
    );
    assert_eq!(membership[&member("d", "4")], vec![(GroupRef::Auto("zdf".to_string()), "ZDF".to_string())]);
    assert_eq!(membership[&member("e", "5")], vec![(GroupRef::Auto("new".to_string()), "New name".to_string())]);
}

#[test]
fn membership_cell_text_formats_empty_single_and_multi_holder_labels() {
    assert_eq!(membership_cell_text(&[]), "\u{2014}");
    assert_eq!(membership_cell_text(&[(GroupRef::Manual("a".to_string()), "Sport".to_string())]), "Sport");
    assert_eq!(
        membership_cell_text(&[
            (GroupRef::Manual("a".to_string()), "Sport".to_string()),
            (GroupRef::Manual("b".to_string()), "News".to_string()),
        ]),
        "Sport +1"
    );
    assert_eq!(
        membership_cell_text(&[
            (GroupRef::Manual("a".to_string()), "Sport".to_string()),
            (GroupRef::Manual("b".to_string()), "News".to_string()),
            (GroupRef::Manual("c".to_string()), "Kids".to_string()),
        ]),
        "Sport +2"
    );
}

#[test]
fn holders_and_keys_point_at_the_draft_entries() {
    let channel = member("p", "1");
    let mut draft = TargetFailoverOverridesDto::new("T");
    draft.groups.push(ManualFailoverGroupDto {
        id: "sport".to_string(),
        name: "Sport".to_string(),
        members: vec![channel.clone().into()],
        ..Default::default()
    });
    draft.auto_overrides.push(AutoGroupOverrideDto {
        auto_key: "zdf".to_string(),
        add: vec![channel.clone()],
        ..Default::default()
    });
    draft.auto_overrides.push(AutoGroupOverrideDto {
        auto_key: "rtl".to_string(),
        order: vec![channel.clone().into()],
        ..Default::default()
    });
    assert_eq!(
        holders(&draft, &channel),
        vec![GroupRef::Manual("sport".to_string()), GroupRef::Auto("zdf".to_string())]
    );
    assert_eq!(group_ref_for_key(&draft, "sport"), GroupRef::Manual("sport".to_string()));
    assert_eq!(group_ref_for_key(&draft, "zdf"), GroupRef::Auto("zdf".to_string()));
}

#[test]
fn problem_total_adds_every_kind_of_problem() {
    let diagnostics = FailoverOverrideDiagnosticsDto {
        stale_auto_overrides: vec!["a".to_string()],
        inactive_manual_groups: vec![InactiveManualGroupDto { id: "b".to_string(), resolved: 0 }],
        conflicting_refs: vec![member("p", "1"), member("p", "2")],
        unresolved_refs: vec![UnresolvedRefDto { group: "c".to_string(), member_ref: member("p", "3") }],
        dissolved: vec!["d".to_string()],
        ..Default::default()
    };
    let findings = vec![OverrideValidationError::EmptyManualId];
    assert_eq!(problem_total(&diagnostics, &findings, 3, 2), 1 + 1 + 1 + 2 + 3 + 2);
    assert_eq!(problem_total(&FailoverOverrideDiagnosticsDto::default(), &[], 0, 0), 0);
}

#[test]
fn metadata_and_policy_are_read_from_the_draft_override() {
    let mut draft = TargetFailoverOverridesDto::new("T");
    draft.groups.push(ManualFailoverGroupDto {
        id: "sport".to_string(),
        name: "Sport".to_string(),
        logo: Some("https://example.invalid/l.png".to_string()),
        policy: Some(FailoverGroupPolicy::Priority),
        ..Default::default()
    });
    draft.auto_overrides.push(AutoGroupOverrideDto {
        auto_key: "zdf".to_string(),
        name: Some("ZDF HD".to_string()),
        epg_channel_id: Some("zdf.de".to_string()),
        ..Default::default()
    });

    let manual = GroupRef::Manual("sport".to_string());
    assert_eq!(meta_of(&draft, &manual).name.as_deref(), Some("Sport"));
    assert_eq!(meta_of(&draft, &manual).logo.as_deref(), Some("https://example.invalid/l.png"));
    assert_eq!(policy_of(&draft, &manual), Some(FailoverGroupPolicy::Priority));

    let auto = GroupRef::Auto("zdf".to_string());
    assert_eq!(meta_of(&draft, &auto).epg_channel_id.as_deref(), Some("zdf.de"));
    assert_eq!(policy_of(&draft, &auto), None);

    let untouched = GroupRef::Auto("rtl".to_string());
    assert_eq!(meta_of(&draft, &untouched), FailoverGroupMeta::default());
}

#[test]
fn form_values_are_normalized_like_the_draft_stores_them() {
    let meta = FailoverGroupMeta {
        name: Some("  Das Erste ".to_string()),
        logo: Some("   ".to_string()),
        epg_channel_id: None,
        playlist_group: Some("News".to_string()),
    };
    let normalized = meta.normalized();
    assert_eq!(normalized.name.as_deref(), Some("Das Erste"));
    assert_eq!(normalized.logo, None);
    assert_eq!(normalized.playlist_group.as_deref(), Some("News"));
    assert_eq!(normalized, normalized.normalized());
}

#[test]
fn a_finished_playlist_update_publishes_changes_for_its_processed_targets_only() {
    let run = |state| PlaylistUpdateRunStateEvent::uncorrelated(state).with_targets(vec!["main".to_string()]);
    for state in [PlaylistUpdateState::Success, PlaylistUpdateState::Partial] {
        assert!(update_publishes_changes(&run(state), "main"));
        assert!(!update_publishes_changes(&run(state), "kids"));
        assert!(!update_publishes_changes(&PlaylistUpdateRunStateEvent::uncorrelated(state), "main"));
    }
    assert!(!update_publishes_changes(&run(PlaylistUpdateState::Failure), "main"));
}

#[test]
fn rule_status_maps_resolved_unresolved_ambiguous_and_static_selectors() {
    let static_ok = MemberSelectorDto::from(member("p", "1"));
    let static_missing = MemberSelectorDto::from(member("p", "99"));
    let dyn_resolved = MemberSelectorDto { name_regex: Some("Sport".to_string()), ..Default::default() };
    let dyn_unresolved = MemberSelectorDto { name: Some("Missing".to_string()), ..Default::default() };
    let dyn_ambiguous = MemberSelectorDto { title: Some("News".to_string()), ..Default::default() };

    let group_dto = dto_group("sport", FailoverGroupOrigin::Manual, &[dto_member("p", "1"), dto_member("p", "2")]);
    let reports = vec![
        SelectorReportDto {
            group: "sport".to_string(),
            manual: true,
            index: 2,
            selector: dyn_resolved.clone(),
            status: SelectorStatus::Resolved,
            matched: vec![member("p", "2"), member("p", "3")],
        },
        SelectorReportDto {
            group: "sport".to_string(),
            manual: true,
            index: 3,
            selector: dyn_unresolved.clone(),
            status: SelectorStatus::Unresolved,
            matched: Vec::new(),
        },
        SelectorReportDto {
            group: "sport".to_string(),
            manual: true,
            index: 4,
            selector: dyn_ambiguous.clone(),
            status: SelectorStatus::Ambiguous,
            matched: vec![member("p", "4"), member("p", "5"), member("p", "6")],
        },
        SelectorReportDto {
            group: "zdf".to_string(),
            manual: false,
            index: 0,
            selector: dyn_unresolved.clone(),
            status: SelectorStatus::Unresolved,
            matched: Vec::new(),
        },
    ];

    let preview = Some((reports.as_slice(), Some(&group_dto)));
    assert_eq!(rule_status(preview, true, "sport", 0, &static_ok), Some(RuleStatus::Resolved(1)));
    assert_eq!(rule_status(preview, true, "sport", 1, &static_missing), Some(RuleStatus::Unresolved));
    assert_eq!(rule_status(preview, true, "sport", 2, &dyn_resolved), Some(RuleStatus::Resolved(2)));
    assert_eq!(rule_status(preview, true, "sport", 3, &dyn_unresolved), Some(RuleStatus::Unresolved));
    assert_eq!(rule_status(preview, true, "sport", 4, &dyn_ambiguous), Some(RuleStatus::Ambiguous(3)));
    // Manual vs auto namespace separation.
    assert_eq!(rule_status(preview, false, "sport", 2, &dyn_resolved), None);
    assert_eq!(rule_status(preview, false, "zdf", 0, &dyn_unresolved), Some(RuleStatus::Unresolved));
    assert_eq!(rule_status(preview, true, "zdf", 0, &dyn_unresolved), None);
    // No preview loaded yet.
    assert_eq!(rule_status(None, true, "sport", 0, &static_ok), None);
}

#[test]
fn problem_total_and_group_rows_count_unresolved_and_ambiguous_selector_reports() {
    let dyn_ok = MemberSelectorDto { name: Some("OK".to_string()), ..Default::default() };
    let dyn_bad = MemberSelectorDto { name: Some("Bad".to_string()), ..Default::default() };
    let dyn_ambig = MemberSelectorDto { title: Some("Dup".to_string()), ..Default::default() };

    let diagnostics = FailoverOverrideDiagnosticsDto {
        selector_reports: vec![
            SelectorReportDto {
                group: "sport".to_string(),
                manual: true,
                index: 0,
                selector: dyn_ok,
                status: SelectorStatus::Resolved,
                matched: vec![member("p", "1")],
            },
            SelectorReportDto {
                group: "sport".to_string(),
                manual: true,
                index: 1,
                selector: dyn_bad.clone(),
                status: SelectorStatus::Unresolved,
                matched: Vec::new(),
            },
            SelectorReportDto {
                group: "zdf".to_string(),
                manual: false,
                index: 0,
                selector: dyn_ambig,
                status: SelectorStatus::Ambiguous,
                matched: vec![member("p", "2"), member("p", "3")],
            },
        ],
        ..Default::default()
    };

    // Resolved report is not counted; Unresolved + Ambiguous = 2.
    assert_eq!(problem_total(&diagnostics, &[], 0, 0), 2);
    assert_eq!(selector_report_group_ref(&diagnostics.selector_reports[1]), GroupRef::Manual("sport".to_string()));
    assert_eq!(selector_report_group_ref(&diagnostics.selector_reports[2]), GroupRef::Auto("zdf".to_string()));

    let preview = FailoverGroupListDto {
        groups: vec![
            dto_group("sport", FailoverGroupOrigin::Manual, &[dto_member("p", "1")]),
            dto_group("zdf", FailoverGroupOrigin::AutoEdited, &[dto_member("p", "2")]),
            dto_group("ard", FailoverGroupOrigin::Auto, &[dto_member("p", "4")]),
        ],
        diagnostics,
        ..Default::default()
    };
    let rows = build_rows(Some(&preview), &TargetFailoverOverridesDto::new("T"));
    assert!(rows[0].problem, "manual group with Unresolved selector report is marked");
    assert!(rows[1].problem, "auto group with Ambiguous selector report is marked");
    assert!(!rows[2].problem, "auto group without problems stays clean");
}

#[test]
fn member_reorder_disabled_and_dynamic_member_predicates() {
    let mut draft = TargetFailoverOverridesDto::new("T");
    draft.groups.push(ManualFailoverGroupDto {
        id: "static-only".to_string(),
        name: "Static".to_string(),
        members: vec![member("p", "1").into(), member("p", "2").into()],
        ..Default::default()
    });
    draft.groups.push(ManualFailoverGroupDto {
        id: "mixed".to_string(),
        name: "Mixed".to_string(),
        members: vec![
            member("p", "1").into(),
            MemberSelectorDto { name_regex: Some("HD".to_string()), ..Default::default() },
            member("p", "3").into(),
        ],
        ..Default::default()
    });
    draft.auto_overrides.push(AutoGroupOverrideDto {
        auto_key: "zdf".to_string(),
        order: vec![member("p", "3").into()],
        ..Default::default()
    });
    draft.auto_overrides.push(AutoGroupOverrideDto {
        auto_key: "rtl".to_string(),
        order: vec![MemberSelectorDto { title: Some("RTL HD".to_string()), ..Default::default() }],
        ..Default::default()
    });

    assert!(!member_reorder_disabled(&draft, &GroupRef::Manual("static-only".to_string())));
    assert!(member_reorder_disabled(&draft, &GroupRef::Manual("mixed".to_string())));
    assert!(!member_reorder_disabled(&draft, &GroupRef::Auto("zdf".to_string())));
    assert!(!member_reorder_disabled(&draft, &GroupRef::Auto("ard".to_string())));
    assert!(member_reorder_disabled(&draft, &GroupRef::Auto("rtl".to_string())));

    let reports = vec![SelectorReportDto {
        group: "mixed".to_string(),
        manual: true,
        index: 1,
        selector: draft.groups[1].members[1].clone(),
        status: SelectorStatus::Resolved,
        matched: vec![member("p", "2"), member("p", "1")],
    }];
    // p/1 is matched by static selector at index 0 AND dynamic selector at index 1.
    assert!(is_dynamic_member(&draft, &GroupRef::Manual("mixed".to_string()), &member("p", "1"), &reports));
    // p/2 is produced by dynamic selector at index 1.
    assert!(is_dynamic_member(&draft, &GroupRef::Manual("mixed".to_string()), &member("p", "2"), &reports));
    // p/3 is static-only in `mixed`, not matched by the dynamic rule.
    assert!(!is_dynamic_member(&draft, &GroupRef::Manual("mixed".to_string()), &member("p", "3"), &reports));
    // Static-only group members are never dynamic.
    assert!(!is_dynamic_member(&draft, &GroupRef::Manual("static-only".to_string()), &member("p", "1"), &reports));
    // Auto group members can always be moved/removed.
    assert!(!is_dynamic_member(&draft, &GroupRef::Auto("rtl".to_string()), &member("p", "2"), &reports));
}

#[test]
fn rule_dialog_validation_checks_stream_id_and_regex() {
    assert!(!can_save_rule(SelectorKind::StreamId, "", "42"));
    assert!(!can_save_rule(SelectorKind::StreamId, "prov", ""));
    assert!(can_save_rule(SelectorKind::StreamId, "prov", "42"));

    assert!(can_save_rule(SelectorKind::Name, "", "Sport 1"));
    assert!(!can_save_rule(SelectorKind::Name, "prov", "   "));

    assert!(rule_regex_error(SelectorKind::NameRegex, "^Sport.*HD$").is_none());
    assert!(can_save_rule(SelectorKind::NameRegex, "", "^Sport.*HD$"));
    assert!(rule_regex_error(SelectorKind::NameRegex, "[unclosed").is_some());
    assert!(!can_save_rule(SelectorKind::NameRegex, "", "[unclosed"));
}

#[test]
fn membership_skips_deleted_manual_groups_from_stale_preview() {
    let preview = FailoverGroupListDto {
        groups: vec![
            dto_group("zdf", FailoverGroupOrigin::Auto, &[dto_member("a", "1")]),
            dto_group("deleted", FailoverGroupOrigin::Manual, &[dto_member("b", "2")]),
            dto_group("kept", FailoverGroupOrigin::Manual, &[dto_member("c", "3")]),
        ],
        ..Default::default()
    };
    let mut draft = TargetFailoverOverridesDto::new("T");
    draft.groups.push(ManualFailoverGroupDto {
        id: "kept".to_string(),
        name: "KEPT".to_string(),
        members: vec![MemberSelectorDto { name: Some("C".to_string()), ..Default::default() }],
        ..Default::default()
    });
    let membership = membership_of(Some(&preview), &draft);
    assert_eq!(membership.len(), 2);
    assert_eq!(membership[&member("a", "1")], vec![(GroupRef::Auto("zdf".to_string()), "ZDF".to_string())]);
    assert_eq!(membership[&member("c", "3")], vec![(GroupRef::Manual("kept".to_string()), "KEPT".to_string())]);
    assert!(!membership.contains_key(&member("b", "2")));
}

#[test]
fn rule_editable_allows_at_most_one_criterion() {
    let one_criterion =
        MemberSelectorDto { input: "p1".to_string(), name: Some("Sport".to_string()), ..Default::default() };
    let static_ref = MemberSelectorDto::from(member("p1", "42"));
    let two_criteria = MemberSelectorDto {
        input: "p1".to_string(),
        name: Some("Sport".to_string()),
        group: Some("Live".to_string()),
        ..Default::default()
    };

    assert!(rule_editable(&one_criterion));
    assert!(rule_editable(&static_ref));
    assert!(!rule_editable(&two_criteria));
}

#[test]
fn can_add_candidate_row_hides_action_for_blocking_dynamic_manual_holder() {
    let dyn_rule = MemberSelectorDto { name: Some("Sport".to_string()), ..Default::default() };
    let (a, b) = (member("p", "1"), member("p", "2"));
    let mut draft = TargetFailoverOverridesDto::new("T");
    draft.groups.push(ManualFailoverGroupDto {
        id: "dyn_excl".to_string(),
        name: "Dyn".to_string(),
        members: vec![dyn_rule.clone()],
        ..Default::default()
    });
    draft.groups.push(ManualFailoverGroupDto {
        id: "dyn_shared".to_string(),
        name: "Dyn Shared".to_string(),
        shared: true,
        members: vec![dyn_rule],
        ..Default::default()
    });
    draft.groups.push(ManualFailoverGroupDto {
        id: "static_excl".to_string(),
        name: "Static".to_string(),
        members: vec![b.clone().into()],
        ..Default::default()
    });
    draft.groups.push(ManualFailoverGroupDto {
        id: "target_excl".to_string(),
        name: "Target Excl".to_string(),
        ..Default::default()
    });
    draft.groups.push(ManualFailoverGroupDto {
        id: "target_shared".to_string(),
        name: "Target Shared".to_string(),
        shared: true,
        ..Default::default()
    });

    let dyn_excl_holder = vec![(GroupRef::Manual("dyn_excl".to_string()), "Dyn".to_string())];
    let dyn_shared_holder = vec![(GroupRef::Manual("dyn_shared".to_string()), "Dyn Shared".to_string())];
    let static_holder = vec![(GroupRef::Manual("static_excl".to_string()), "Static".to_string())];

    assert!(!can_add_candidate_row(&draft, &dyn_excl_holder, &GroupRef::Manual("target_excl".to_string()), &a, &[]));
    assert!(!can_add_candidate_row(&draft, &dyn_excl_holder, &GroupRef::Manual("target_shared".to_string()), &a, &[]));
    assert!(!can_add_candidate_row(&draft, &dyn_shared_holder, &GroupRef::Manual("target_excl".to_string()), &a, &[]));
    assert!(can_add_candidate_row(&draft, &dyn_shared_holder, &GroupRef::Manual("target_shared".to_string()), &a, &[]));
    assert!(can_add_candidate_row(&draft, &static_holder, &GroupRef::Manual("target_excl".to_string()), &b, &[]));
    assert!(!can_add_candidate_row(&draft, &static_holder, &GroupRef::Manual("static_excl".to_string()), &b, &[]));
}

#[test]
fn focus_fallback_search_seed_skips_when_user_edited_search_during_lookup() {
    let empty_focus = ChannelPreselect { member_ref: member("p", "1"), title: String::new() };
    let titled_focus = ChannelPreselect { member_ref: member("p", "1"), title: "Preset".to_string() };
    let found = shared::model::CandidateDto {
        member_ref: member("p", "1"),
        title: "  Catalog Title ".to_string(),
        logo: String::new(),
        playlist_group: "Group".to_string(),
        provider_id: 1,
        has_archive: false,
        group_key: None,
        group_keys: Vec::new(),
        excluded: false,
    };
    let blank_found = shared::model::CandidateDto { title: "   ".to_string(), ..found.clone() };

    assert_eq!(focus_fallback_search_seed(&empty_focus, &found, 3, 3), Some("Catalog Title".to_string()));
    assert_eq!(focus_fallback_search_seed(&empty_focus, &found, 3, 4), None);
    assert_eq!(focus_fallback_search_seed(&titled_focus, &found, 3, 3), None);
    assert_eq!(focus_fallback_search_seed(&empty_focus, &blank_found, 3, 3), None);
}

#[test]
fn new_group_from_selection_op_excludes_dynamic_holders_and_returns_none_when_all_blocked() {
    let dyn_rule = MemberSelectorDto { name: Some("Sport".to_string()), ..Default::default() };
    let (a, b, c, d) = (member("p", "1"), member("p", "2"), member("p", "3"), member("p", "4"));
    let mut draft = TargetFailoverOverridesDto::new("T");
    draft.groups.push(ManualFailoverGroupDto {
        id: "dyn_excl".to_string(),
        name: "Dyn".to_string(),
        members: vec![dyn_rule.clone()],
        ..Default::default()
    });
    draft.groups.push(ManualFailoverGroupDto {
        id: "dyn_shared".to_string(),
        name: "Dyn Shared".to_string(),
        shared: true,
        members: vec![dyn_rule],
        ..Default::default()
    });
    draft.groups.push(ManualFailoverGroupDto {
        id: "static_excl".to_string(),
        name: "Static".to_string(),
        members: vec![c.clone().into()],
        ..Default::default()
    });

    let mut membership = Membership::new();
    membership.insert(a.clone(), vec![(GroupRef::Manual("dyn_excl".to_string()), "Dyn".to_string())]);
    membership.insert(b.clone(), vec![(GroupRef::Manual("dyn_shared".to_string()), "Dyn Shared".to_string())]);
    membership.insert(c.clone(), vec![(GroupRef::Manual("static_excl".to_string()), "Static".to_string())]);

    assert!(!has_new_group_member(&draft, [&a, &b], &membership, &[]));
    assert_eq!(new_group_members(&draft, [&a, &b], &membership, &[]), Vec::new());
    assert_eq!(
        new_group_from_selection_op(&draft, "Empty".to_string(), [&a, &b], &membership, &[], "ab12".to_string()),
        None
    );

    let expected_members =
        vec![(c.clone(), vec![GroupRef::Manual("static_excl".to_string())]), (d.clone(), Vec::new())];
    assert!(has_new_group_member(&draft, [&a, &b, &c, &d], &membership, &[]));
    assert_eq!(new_group_members(&draft, [&a, &b, &c, &d], &membership, &[]), expected_members);
    assert_eq!(
        new_group_from_selection_op(
            &draft,
            "Mixed".to_string(),
            [&a, &b, &c, &d],
            &membership,
            &[],
            "ab12".to_string()
        ),
        Some(DraftOp::NewGroupFromSelection {
            name: "Mixed".to_string(),
            members: expected_members,
            id_suffix: "ab12".to_string(),
        })
    );
}

#[test]
fn can_add_candidate_row_allows_action_after_only_dynamic_selector_is_removed() {
    let a = member("p", "1");
    let dyn_rule = MemberSelectorDto { name: Some("Sport".to_string()), ..Default::default() };
    let mut draft = TargetFailoverOverridesDto::new("T");
    draft.groups.push(ManualFailoverGroupDto {
        id: "dyn_excl".to_string(),
        name: "Dyn".to_string(),
        members: vec![dyn_rule],
        ..Default::default()
    });
    draft.groups.push(ManualFailoverGroupDto {
        id: "target".to_string(),
        name: "Target".to_string(),
        ..Default::default()
    });
    let stale_holder = vec![(GroupRef::Manual("dyn_excl".to_string()), "Dyn".to_string())];
    let target = GroupRef::Manual("target".to_string());

    assert!(!can_add_candidate_row(&draft, &stale_holder, &target, &a, &[]));
    DraftOp::RemoveSelector { group: "dyn_excl".to_string(), index: 0 }.apply(&mut draft);
    assert!(can_add_candidate_row(&draft, &stale_holder, &target, &a, &[]));
}

#[test]
fn candidate_row_and_new_group_filter_respect_reports_when_static_ref_also_present() {
    let (a, other) = (member("p", "1"), member("p", "2"));
    let dyn_rule = MemberSelectorDto { name: Some("Sport".to_string()), ..Default::default() };
    let mut draft = TargetFailoverOverridesDto::new("T");
    draft.groups.push(ManualFailoverGroupDto {
        id: "mixed".to_string(),
        name: "Mixed".to_string(),
        members: vec![a.clone().into(), dyn_rule.clone()],
        ..Default::default()
    });
    draft.groups.push(ManualFailoverGroupDto {
        id: "target".to_string(),
        name: "Target".to_string(),
        ..Default::default()
    });

    let holder = vec![(GroupRef::Manual("mixed".to_string()), "Mixed".to_string())];
    let target = GroupRef::Manual("target".to_string());
    let mut membership = Membership::new();
    membership.insert(a.clone(), holder.clone());

    let matching_reports = vec![SelectorReportDto {
        group: "mixed".to_string(),
        manual: true,
        index: 1,
        selector: dyn_rule.clone(),
        status: SelectorStatus::Resolved,
        matched: vec![a.clone()],
    }];
    assert!(!can_add_candidate_row(&draft, &holder, &target, &a, &matching_reports));
    assert!(!has_new_group_member(&draft, [&a], &membership, &matching_reports));
    assert_eq!(
        new_group_from_selection_op(
            &draft,
            "Blocked".to_string(),
            [&a],
            &membership,
            &matching_reports,
            "ab12".to_string()
        ),
        None
    );

    let non_matching_reports = vec![SelectorReportDto {
        group: "mixed".to_string(),
        manual: true,
        index: 1,
        selector: dyn_rule,
        status: SelectorStatus::Resolved,
        matched: vec![other],
    }];
    assert!(can_add_candidate_row(&draft, &holder, &target, &a, &non_matching_reports));
    assert!(has_new_group_member(&draft, [&a], &membership, &non_matching_reports));
    assert_eq!(
        new_group_from_selection_op(
            &draft,
            "Allowed".to_string(),
            [&a],
            &membership,
            &non_matching_reports,
            "ab12".to_string()
        ),
        Some(DraftOp::NewGroupFromSelection {
            name: "Allowed".to_string(),
            members: vec![(a, vec![GroupRef::Manual("mixed".to_string())])],
            id_suffix: "ab12".to_string(),
        })
    );
}

#[test]
fn circuit_reset_error_surfaces_failures() {
    assert_eq!(circuit_reset_error(&Ok::<(), String>(())), None);
    assert_eq!(circuit_reset_error(&Err::<(), String>("gone".to_string())), Some("gone".to_string()));
}
