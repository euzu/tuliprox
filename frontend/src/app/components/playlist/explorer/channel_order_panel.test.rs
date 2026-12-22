use super::*;
use shared::model::{PlaylistItemType, TargetGroupCluster, UiItemExplorerMeta, XtreamCluster};
use std::sync::Arc;

fn item(virtual_id: u32, input: &str, provider_id: &str, override_id: Option<&str>) -> Rc<UiPlaylistItem> {
    Rc::new(UiPlaylistItem {
        virtual_id,
        provider_id: Arc::from(provider_id),
        name: Arc::from(format!("Channel {virtual_id}")),
        title: Arc::from(format!("Channel {virtual_id}")),
        group: Arc::from("News"),
        input_name: Arc::from(input),
        item_type: PlaylistItemType::Live,
        xtream_cluster: XtreamCluster::Live,
        explorer_meta: override_id
            .map(|id| UiItemExplorerMeta { override_id: Some(Arc::from(id)), ..Default::default() }),
        ..Default::default()
    })
}

fn entry(input: &str, id: &str) -> ChannelOrderEntryDto {
    ChannelOrderEntryDto { input: input.to_string(), kind: OverrideItemKind::Live, id: id.to_string() }
}

fn keys(rows: &[ChannelOrderRow]) -> Vec<&str> { rows.iter().map(|row| row.key.as_str()).collect() }

#[test]
fn rows_mark_empty_and_duplicate_ids_unsavable() {
    let items = vec![
        item(1, "provider-a", "10", None),
        item(2, "provider-a", "", None),
        item(3, "provider-a", "20", None),
        item(4, "provider-a", "20", None),
        item(5, "provider-b", "20", None),
        item(6, "provider-a", "provider-side", Some("urlhash-v1:abc")),
    ];
    let rows = channel_order_rows(&items, &HashMap::new());
    assert_eq!(keys(&rows), ["1", "2", "3", "4", "5", "6"]);
    assert!(rows[0].savable);
    assert!(!rows[1].savable);
    assert!(!rows[2].savable);
    assert!(!rows[3].savable);
    assert!(rows[4].savable);
    assert!(rows[5].savable);
    assert_eq!(rows[5].entry, Some(entry("provider-a", "urlhash-v1:abc")));
    assert_eq!(rows[1].entry, None);
    assert_eq!(unsavable_channel_count(&rows), 3);
}

#[test]
fn stored_first_merge_orders_saved_rows_before_the_rest() {
    let items = vec![
        item(1, "provider-a", "a", None),
        item(2, "provider-a", "b", None),
        item(3, "provider-a", "c", None),
        item(4, "provider-a", "d", None),
    ];
    let rows = channel_order_rows(&items, &HashMap::new());
    let stored = vec![entry("provider-a", "c"), entry("provider-a", "a"), entry("provider-a", "gone")];
    assert_eq!(merge_stored_channel_order(&stored, &rows), ["3", "1", "2", "4"]);
    // Duplicate stored entries keep only their first place.
    let stored_dup = vec![entry("provider-a", "c"), entry("provider-a", "c"), entry("provider-a", "a")];
    assert_eq!(merge_stored_channel_order(&stored_dup, &rows), ["3", "1", "2", "4"]);
    assert_eq!(merge_stored_channel_order(&[], &rows), ["1", "2", "3", "4"]);
}

#[test]
fn stored_entry_of_an_unsavable_row_does_not_move_it() {
    let items = vec![
        item(1, "provider-a", "a", None),
        item(2, "provider-a", "dup", None),
        item(3, "provider-a", "dup", None),
        item(4, "provider-a", "b", None),
    ];
    let rows = channel_order_rows(&items, &HashMap::new());
    let stored = vec![entry("provider-a", "b"), entry("provider-a", "dup")];
    assert_eq!(merge_stored_channel_order(&stored, &rows), ["4", "1", "2", "3"]);
}

#[test]
fn request_building_skips_unsavable_rows_and_keeps_draft_order() {
    let items =
        vec![item(1, "provider-a", "a", None), item(2, "provider-a", "", None), item(3, "provider-a", "c", None)];
    let rows = channel_order_rows(&items, &HashMap::new());
    let order = vec!["3".to_string(), "2".to_string(), "1".to_string()];
    assert_eq!(build_channel_order_entries(&order, &rows), [entry("provider-a", "c"), entry("provider-a", "a")],);
    assert_eq!(build_channel_order_entries(&["2".to_string()], &rows), Vec::new());
    assert_eq!(build_channel_order_entries(&[], &rows), Vec::new());
}

#[test]
fn channel_order_limit_boundary_is_exact() {
    assert!(!is_channel_order_over_limit(0));
    assert!(!is_channel_order_over_limit(9_999));
    assert!(!is_channel_order_over_limit(10_000));
    assert!(is_channel_order_over_limit(10_001));
}

#[test]
fn toggle_and_range_selection_follow_the_visible_order() {
    let visible: Vec<String> = ["1", "2", "3", "4", "5"].iter().map(ToString::to_string).collect();
    let mut selected: HashSet<String> = HashSet::new();
    let mut anchor: Option<String> = None;

    toggle_channel_selection(&mut selected, &mut anchor, "2", &visible, false);
    assert_eq!(selected, HashSet::from(["2".to_string()]));
    assert_eq!(anchor.as_deref(), Some("2"));

    toggle_channel_selection(&mut selected, &mut anchor, "4", &visible, true);
    assert_eq!(selected, HashSet::from(["2".to_string(), "3".to_string(), "4".to_string()]));
    assert_eq!(anchor.as_deref(), Some("2"));

    // Shift range backwards from the anchor to row 1.
    toggle_channel_selection(&mut selected, &mut anchor, "1", &visible, true);
    assert_eq!(selected, HashSet::from(["1".to_string(), "2".to_string(), "3".to_string(), "4".to_string()]));

    // Toggling the anchor off repairs it to the first remaining selected visible row.
    toggle_channel_selection(&mut selected, &mut anchor, "2", &visible, false);
    assert_eq!(anchor.as_deref(), Some("1"));

    // Shift without a usable anchor falls back to a single toggle, which re-anchors there.
    let mut anchor: Option<String> = Some("missing".to_string());
    toggle_channel_selection(&mut selected, &mut anchor, "5", &visible, true);
    assert!(selected.contains("5"));
    assert_eq!(anchor.as_deref(), Some("5"));
}

#[test]
fn page_selection_repair_keeps_anchor_inside_selection() {
    let visible: Vec<String> = ["1", "2", "3", "4"].iter().map(ToString::to_string).collect();
    let mut selected: HashSet<String> = HashSet::from(["1".to_string()]);
    let mut anchor: Option<String> = Some("1".to_string());

    set_page_selection(&mut selected, &mut anchor, &["1".to_string(), "2".to_string()], &visible, true);
    assert_eq!(selected, HashSet::from(["1".to_string(), "2".to_string()]));
    assert_eq!(anchor.as_deref(), Some("1"));

    set_page_selection(&mut selected, &mut anchor, &["1".to_string(), "2".to_string()], &visible, false);
    assert!(selected.is_empty());
    assert_eq!(anchor, None);
}

#[test]
fn selection_block_keeps_draft_relative_order() {
    let order: Vec<String> = ["1", "2", "3", "4"].iter().map(ToString::to_string).collect();
    let selected: HashSet<String> = HashSet::from(["4".to_string(), "2".to_string()]);
    assert_eq!(selection_block(&order, &selected), ["2", "4"]);
    assert_eq!(selection_block(&order, &HashSet::new()), Vec::<String>::new());
}

#[test]
fn search_matches_title_and_input_case_insensitively() {
    let items = vec![item(1, "Provider-A", "a", None)];
    let rows = channel_order_rows(&items, &HashMap::new());
    assert!(channel_matches_search(&rows[0], ""));
    assert!(channel_matches_search(&rows[0], "channel 1"));
    assert!(channel_matches_search(&rows[0], "provider-a"));
    assert!(channel_matches_search(&rows[0], "PROVIDER-A"));
    assert!(!channel_matches_search(&rows[0], "sports"));
}

#[test]
fn conflict_reload_merges_stored_order_and_keeps_revision() {
    let items =
        vec![item(1, "provider-a", "a", None), item(2, "provider-a", "b", None), item(3, "provider-a", "c", None)];
    let rows = channel_order_rows(&items, &HashMap::new());
    let dto = ChannelOrderDto {
        target: "main".to_string(),
        cluster: TargetGroupCluster::Live,
        group: "News".to_string(),
        revision: "rev-2".to_string(),
        channels: vec![entry("provider-a", "c"), entry("provider-a", "a")],
    };
    assert_eq!(
        resolve_channel_order_conflict("conflict", Ok(Some(dto)), &rows, "load failed: {error}"),
        ChannelOrderSaveOutcome::ConflictReloaded {
            baseline: vec!["3".to_string(), "1".to_string(), "2".to_string()],
            revision: "rev-2".to_string(),
            saved_exists: true,
            error: "conflict".to_string(),
        },
    );
    assert_eq!(
        resolve_channel_order_conflict("conflict", Ok(None), &rows, "load failed: {error}"),
        ChannelOrderSaveOutcome::ConflictReloaded {
            baseline: vec!["1".to_string(), "2".to_string(), "3".to_string()],
            revision: String::new(),
            saved_exists: false,
            error: "conflict".to_string(),
        },
    );
    assert_eq!(
        resolve_channel_order_conflict("conflict", Err("boom".to_string()), &rows, "load failed: {error}"),
        ChannelOrderSaveOutcome::Failed("load failed: boom".to_string()),
    );
}

#[test]
fn merge_and_request_on_3000_rows_are_exact() {
    let items: Vec<Rc<UiPlaylistItem>> =
        (0..3000).map(|index| item(index, "provider-a", &index.to_string(), None)).collect();
    let rows = channel_order_rows(&items, &HashMap::new());
    assert_eq!(rows.len(), 3000);
    assert_eq!(unsavable_channel_count(&rows), 0);

    let stored = vec![entry("provider-a", "2999"), entry("provider-a", "0")];
    let merged = merge_stored_channel_order(&stored, &rows);
    assert_eq!(merged.len(), 3000);
    assert_eq!(&merged[..3], ["2999", "0", "1"]);
    assert_eq!(merged[2999], "2998");

    let entries = build_channel_order_entries(&merged, &rows);
    assert_eq!(entries.len(), 3000);
    assert_eq!(entries[0].id, "2999");
    assert_eq!(entries[1].id, "0");
    assert_eq!(entries[2999].id, "2998");
}

#[test]
fn rows_of_an_alias_carry_the_parent_input() {
    let class = vec!["provider".to_string(), "provider-alias".to_string()];
    let classes = HashMap::from([("provider".to_string(), class.clone()), ("provider-alias".to_string(), class)]);
    let items = vec![
        item(1, "provider-alias", "10", None),
        item(2, "provider", "20", None),
        item(3, "provider-alias", "20", None),
        item(4, " ", "30", None),
    ];
    let rows = channel_order_rows(&items, &classes);
    assert_eq!(rows[0].entry, Some(entry("provider", "10")));
    assert_eq!(rows[0].input_name, "provider-alias");
    assert_eq!(rows.iter().map(|row| row.savable).collect::<Vec<_>>(), [true, false, false, false]);
    assert_eq!(merge_stored_channel_order(&[entry("provider", "10")], &rows[..2]), ["1", "2"]);
}

#[test]
fn the_draft_survives_changed_rows() {
    let items = vec![item(1, "a", "1", None), item(3, "a", "3", None), item(4, "a", "4", None)];
    let rows: Vec<Rc<ChannelOrderRow>> = channel_order_rows(&items, &HashMap::new()).into_iter().map(Rc::new).collect();
    let draft = ["3", "2", "1"].map(String::from);
    assert_eq!(fit_order_to_rows(&draft, &rows), ["3", "1", "4"]);
}
