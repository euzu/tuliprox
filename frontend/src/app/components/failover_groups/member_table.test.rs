use super::*;
use shared::model::{
    AutoGroupOverrideDto, ChannelMemberRefDto, FailoverGroupMemberDto, ManualFailoverGroupDto, MemberSelectorDto,
    TargetFailoverOverridesDto,
};

fn member(input: &str, stream_id: &str) -> FailoverGroupMemberDto {
    FailoverGroupMemberDto {
        member_vid: None,
        member_ref: ChannelMemberRefDto { input: input.to_string(), stream_id: stream_id.to_string() },
        input_name: input.to_string(),
        title: format!("{input} {stream_id}"),
        provider_id: 1,
        has_archive: false,
        group: None,
    }
}

fn keys(pairs: &[(&str, &str)]) -> Vec<String> { pairs.iter().map(|(i, s)| format!("{i}/{s}")).collect() }

#[test]
fn group_column_sits_after_title_and_can_be_hidden() {
    assert_eq!(MemberColumn::from_index(3), Some(MemberColumn::Title));
    assert_eq!(MemberColumn::from_index(4), Some(MemberColumn::Group));
    assert_eq!(MemberColumn::Group.id(), "group");
    assert_eq!(MemberColumn::Group.label(), "LABEL.GROUP");
    assert!(MemberColumn::Group.definition().can_hide);
}

#[test]
fn member_group_label_shows_the_group_or_a_dash() {
    let mut member = member("a", "1");
    assert_eq!(member_group_label(&member), NO_VALUE);

    member.group = Some("News".to_string());
    assert_eq!(member_group_label(&member), "News");

    member.group = Some(String::new());
    assert_eq!(member_group_label(&member), NO_VALUE);
}

#[test]
fn member_row_key_and_member_keys_preserve_order() {
    let members = vec![member("prov-a", "10"), member("prov-b", "20")];
    assert_eq!(member_row_key(&members[0].member_ref), "prov-a/10");
    assert_eq!(member_keys(&members), vec!["prov-a/10", "prov-b/20"]);
    assert_eq!(member_keys(&[]), Vec::<String>::new());
}

#[test]
fn reorder_rows_by_keys_reorders_updates_indices_and_appends_unlisted() {
    let members = vec![member("a", "1"), member("b", "2"), member("c", "3")];
    let base = member_rows(&members, None);

    let reordered = reorder_rows_by_keys(&base, &keys(&[("c", "3"), ("a", "1"), ("b", "2")]));
    assert_eq!(
        reordered.iter().map(|row| member_row_key(&row.member.member_ref)).collect::<Vec<_>>(),
        keys(&[("c", "3"), ("a", "1"), ("b", "2")])
    );
    assert_eq!(reordered.iter().map(|row| row.index).collect::<Vec<_>>(), vec![0, 1, 2]);

    // Missing or duplicate keys keep every row exactly once with sequential indices.
    let partial = reorder_rows_by_keys(&base, &keys(&[("b", "2"), ("b", "2"), ("missing", "9")]));
    assert_eq!(
        partial.iter().map(|row| member_row_key(&row.member.member_ref)).collect::<Vec<_>>(),
        keys(&[("b", "2"), ("a", "1"), ("c", "3")])
    );
    assert_eq!(partial.iter().map(|row| row.index).collect::<Vec<_>>(), vec![0, 1, 2]);
}

#[test]
fn reorder_move_indices_maps_single_moved_row_and_rejects_noop_or_mismatch() {
    let base = keys(&[("a", "1"), ("b", "2"), ("c", "3"), ("d", "4")]);

    assert_eq!(
        reorder_move_indices(&base, &keys(&[("b", "2"), ("c", "3"), ("a", "1"), ("d", "4")]), "a/1"),
        Some((0, 2))
    );
    assert_eq!(
        reorder_move_indices(&base, &keys(&[("c", "3"), ("a", "1"), ("b", "2"), ("d", "4")]), "c/3"),
        Some((2, 0))
    );
    assert_eq!(
        reorder_move_indices(&base, &keys(&[("b", "2"), ("a", "1"), ("c", "3"), ("d", "4")]), "a/1"),
        Some((0, 1))
    );

    // Unchanged order (such as after Escape cancel or drag back to origin) produces None.
    assert_eq!(reorder_move_indices(&base, &base, "a/1"), None);
    // Mismatched length, unknown key, or multi-row permutation is rejected.
    assert_eq!(reorder_move_indices(&base, &keys(&[("a", "1"), ("b", "2")]), "a/1"), None);
    assert_eq!(reorder_move_indices(&base, &keys(&[("b", "2"), ("a", "1"), ("c", "3"), ("d", "4")]), "x/9"), None);
    assert_eq!(reorder_move_indices(&base, &keys(&[("b", "2"), ("a", "1"), ("d", "4"), ("c", "3")]), "a/1"), None);
}

fn refs_of(members: &[FailoverGroupMemberDto]) -> Vec<ChannelMemberRefDto> {
    members.iter().map(|member| member.member_ref.clone()).collect()
}

fn selectors_of(refs: &[ChannelMemberRefDto]) -> Vec<MemberSelectorDto> {
    refs.iter().cloned().map(MemberSelectorDto::from).collect()
}

#[test]
fn move_last_on_manual_group_puts_member_at_end() {
    let refs = refs_of(&[member("p", "1"), member("p", "2"), member("p", "3")]);
    let group = GroupRef::Manual("sport".to_string());
    let mut section = TargetFailoverOverridesDto::new("Main TV");
    section.groups.push(ManualFailoverGroupDto {
        id: "sport".to_string(),
        name: "Sport".to_string(),
        members: selectors_of(&refs),
        ..Default::default()
    });

    let op = member_action_op(&group, &refs, 0, MemberAction::Last, &Membership::new()).expect("move last op");
    assert_eq!(op, DraftOp::Reorder { group: group.clone(), from: 0, to: 2, current: refs.clone() });
    op.apply(&mut section);
    assert_eq!(section.groups[0].members, selectors_of(&[refs[1].clone(), refs[2].clone(), refs[0].clone()]));
}

#[test]
fn move_last_on_auto_group_with_partial_order_puts_member_last_in_effective_order() {
    // Visible order [b, a, c]: the stored order lists only b, the rest follows in catalog order.
    let refs = refs_of(&[member("p", "2"), member("p", "1"), member("p", "3")]);
    let group = GroupRef::Auto("zdf".to_string());
    let mut section = TargetFailoverOverridesDto::new("Main TV");
    section.auto_overrides.push(AutoGroupOverrideDto {
        auto_key: "zdf".to_string(),
        order: selectors_of(&refs[..1]),
        ..Default::default()
    });

    let op = member_action_op(&group, &refs, 1, MemberAction::Last, &Membership::new()).expect("move last op");
    assert_eq!(op, DraftOp::Reorder { group: group.clone(), from: 1, to: 2, current: refs.clone() });
    op.apply(&mut section);
    // The full effective order is stored, so the moved member is last in the effective order.
    assert_eq!(section.auto_overrides[0].order, selectors_of(&[refs[0].clone(), refs[2].clone(), refs[1].clone()]));
}

#[test]
fn move_last_is_none_when_already_last_or_single_member() {
    let refs = refs_of(&[member("p", "1"), member("p", "2"), member("p", "3")]);
    let group = GroupRef::Auto("zdf".to_string());
    assert_eq!(member_action_op(&group, &refs, 2, MemberAction::Last, &Membership::new()), None);
    assert_eq!(member_action_op(&group, &refs[..1], 0, MemberAction::Last, &Membership::new()), None);
    assert_eq!(member_action_op(&group, &[], 0, MemberAction::Last, &Membership::new()), None);
}

#[test]
fn member_archive_icon_only_for_members_with_archive() {
    let mut with_archive = member("a", "1");
    with_archive.has_archive = true;
    assert_eq!(member_archive_icon(&with_archive), Some("Clock"));
    assert_eq!(member_archive_icon(&member("a", "2")), None);
}

#[test]
fn move_menu_leaves_out_entries_without_effect() {
    let ids = |index, last| move_options(index, last).map(|(id, _)| id).collect::<Vec<_>>();
    assert_eq!(ids(0, 2), ["down", "last"]);
    assert_eq!(ids(1, 2), ["up", "down", "first", "last"]);
    assert_eq!(ids(2, 2), ["up", "first"]);
    assert_eq!(ids(0, 0), Vec::<&str>::new());
}
