use super::*;
use crate::app::components::failover_groups::state::{FailoverGroupsEditorAction, FailoverGroupsEditorState};
use std::rc::Rc;
use yew::Reducible;

fn editable() -> Vec<String> { vec!["Main TV".to_string(), "Sport".to_string()] }

#[test]
fn navigation_preselects_target_and_group() {
    let preselect = FailoverGroupsPreselect {
        group: Some(GroupRef::Manual("zdf".to_string())),
        ..FailoverGroupsPreselect::for_target("Sport").with_group_search("ZDF")
    };

    assert_eq!(preselected_target(&preselect, &editable()), Some("Sport"));
    assert_eq!(preselect.group_search.as_deref(), Some("ZDF"));

    let state = Rc::new(FailoverGroupsEditorState::new("Sport"))
        .reduce(FailoverGroupsEditorAction::Select(preselect.group.clone()));
    assert_eq!(state.selected, Some(GroupRef::Manual("zdf".to_string())));
}

#[test]
fn navigation_ignores_targets_that_cannot_be_edited() {
    let preselect = FailoverGroupsPreselect::for_target("Gone");
    assert_eq!(preselected_target(&preselect, &editable()), None);
    assert_eq!(preselected_target(&preselect, &[]), None);
}

#[test]
fn navigation_is_applied_once_per_request() {
    let first = NumberedPreselect { seq: 1, preselect: FailoverGroupsPreselect::for_target("Sport") };
    let second = NumberedPreselect { seq: 2, preselect: FailoverGroupsPreselect::for_target("Sport") };
    let mut applied = 0;

    assert!(take_unapplied(&mut applied, None).is_none());
    assert!(take_unapplied(&mut applied, Some(&first)).is_some());
    assert!(take_unapplied(&mut applied, Some(&first)).is_none(), "a re-render must not apply it again");
    assert!(take_unapplied(&mut applied, Some(&second)).is_some(), "the same target again is a new request");
}

fn candidate(input: &str, stream_id: &str, title: &str) -> CandidateDto {
    CandidateDto {
        member_ref: ChannelMemberRefDto { input: input.to_string(), stream_id: stream_id.to_string() },
        title: title.to_string(),
        logo: String::new(),
        playlist_group: "Group".to_string(),
        provider_id: 1,
        has_archive: false,
        group_key: None,
        group_keys: Vec::new(),
        excluded: false,
    }
}

#[test]
fn channel_preselect_prefills_the_candidate_search_with_its_title() {
    let member = ChannelMemberRefDto { input: "prov-a".to_string(), stream_id: "42".to_string() };
    let preselect = FailoverGroupsPreselect::for_target("Sport").with_channel(member.clone(), "  ZDF HD ");

    let channel = preselect.channel.as_ref().expect("channel preselected");
    assert_eq!(channel.member_ref, member);
    assert_eq!(channel.query(), "ZDF HD");
}

#[test]
fn channel_focus_is_taken_once_per_sequence_including_zero() {
    let channel = ChannelPreselect {
        member_ref: ChannelMemberRefDto { input: "prov-a".to_string(), stream_id: "42".to_string() },
        title: "Sport 1".to_string(),
    };
    let zero = NumberedChannel { seq: 0, channel: channel.clone() };
    let next = NumberedChannel { seq: 1, channel };
    let mut applied = None;

    assert!(take_channel_focus(&mut applied, None).is_none());
    assert!(take_channel_focus(&mut applied, Some(&zero)).is_some());
    assert!(take_channel_focus(&mut applied, Some(&zero)).is_none());
    assert!(take_channel_focus(&mut applied, Some(&next)).is_some());
}

#[test]
fn focus_lookup_resolves_matching_identity_or_not_in_catalog() {
    let target = ChannelMemberRefDto { input: "prov-a".to_string(), stream_id: "42".to_string() };
    let expected = candidate("prov-a", "42", "Sport 1");
    let other = candidate("prov-b", "99", "Other");

    assert_eq!(
        resolve_focus_lookup(CandidatePageDto { total: 1, items: vec![expected.clone()] }, &target),
        FocusLookupOutcome::Found(expected)
    );
    assert_eq!(
        resolve_focus_lookup(CandidatePageDto { total: 0, items: Vec::new() }, &target),
        FocusLookupOutcome::NotInCatalog
    );
    assert_eq!(
        resolve_focus_lookup(CandidatePageDto { total: 1, items: vec![other] }, &target),
        FocusLookupOutcome::NotInCatalog
    );
}

#[test]
fn focus_search_seed_uses_preselect_title_or_falls_back_to_fetched_title() {
    let with_title = ChannelPreselect {
        member_ref: ChannelMemberRefDto { input: "prov-a".to_string(), stream_id: "1".to_string() },
        title: "  ZDF HD ".to_string(),
    };
    let empty_title = ChannelPreselect {
        member_ref: ChannelMemberRefDto { input: "prov-a".to_string(), stream_id: "1".to_string() },
        title: "   ".to_string(),
    };
    let found = candidate("prov-a", "1", "  Catalog Title ");

    assert_eq!(focus_search_seed(&with_title, Some(&found)), "ZDF HD");
    assert_eq!(focus_search_seed(&empty_title, Some(&found)), "Catalog Title");
    assert_eq!(focus_search_seed(&empty_title, None), "");
}

#[test]
fn merge_pinned_candidates_places_pinned_first_and_deduplicates_identity() {
    let pinned = candidate("prov-a", "42", "Sport 1");
    let first = candidate("prov-b", "1", "Sport 1");
    let dup = candidate("prov-a", "42", "Sport 1");
    let last = candidate("prov-c", "2", "Sport 2");
    let items = vec![first.clone(), dup, last.clone()];

    assert_eq!(merge_pinned_candidates(None, &items), vec![(&first, false), (&pinned, false), (&last, false)]);
    assert_eq!(merge_pinned_candidates(Some(&pinned), &items), vec![(&pinned, true), (&first, false), (&last, false)]);
    assert_eq!(merge_pinned_candidates(Some(&pinned), &[]), vec![(&pinned, true)]);
}
