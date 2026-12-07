use super::*;
use shared::model::{ChannelMemberRefDto, FailoverGroupMemberDto};

fn member(input: &str, stream_id: &str) -> FailoverGroupMemberDto {
    FailoverGroupMemberDto {
        member_vid: None,
        member_ref: ChannelMemberRefDto { input: input.to_string(), stream_id: stream_id.to_string() },
        input_name: input.to_string(),
        title: format!("{input} {stream_id}"),
        provider_id: 1,
        has_archive: false,
    }
}

fn keys(pairs: &[(&str, &str)]) -> Vec<String> { pairs.iter().map(|(i, s)| format!("{i}/{s}")).collect() }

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
