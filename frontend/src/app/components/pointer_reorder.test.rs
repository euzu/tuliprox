use super::*;

#[test]
fn drop_position_handles_empty_list_and_single_dragged_item() {
    let empty: [(&str, f64); 0] = [];
    assert_eq!(drop_position(&empty, "a", 50.0), 0);
    assert_eq!(drop_position(&[("a", 20.0)], "a", 50.0), 0);
}

#[test]
fn drop_position_places_above_first_between_rows_and_below_last() {
    let midpoints = [("a", 20.0), ("b", 60.0), ("c", 100.0)];

    // Dragging a non-listed id checks pure midpoint boundaries.
    assert_eq!(drop_position(&midpoints, "x", 5.0), 0);
    assert_eq!(drop_position(&midpoints, "x", 20.0), 0);
    assert_eq!(drop_position(&midpoints, "x", 40.0), 1);
    assert_eq!(drop_position(&midpoints, "x", 80.0), 2);
    assert_eq!(drop_position(&midpoints, "x", 120.0), 3);

    // Dragging the middle row skips its own midpoint.
    assert_eq!(drop_position(&midpoints, "b", 10.0), 0);
    assert_eq!(drop_position(&midpoints, "b", 40.0), 1);
    assert_eq!(drop_position(&midpoints, "b", 65.0), 1);
    assert_eq!(drop_position(&midpoints, "b", 100.0), 1);
    assert_eq!(drop_position(&midpoints, "b", 120.0), 2);

    // Dragging the first row skips its midpoint.
    assert_eq!(drop_position(&midpoints, "a", 10.0), 0);
    assert_eq!(drop_position(&midpoints, "a", 60.0), 0);
    assert_eq!(drop_position(&midpoints, "a", 80.0), 1);
    assert_eq!(drop_position(&midpoints, "a", 120.0), 2);

    // Dragging the last row skips its midpoint.
    assert_eq!(drop_position(&midpoints, "c", 10.0), 0);
    assert_eq!(drop_position(&midpoints, "c", 40.0), 1);
    assert_eq!(drop_position(&midpoints, "c", 120.0), 2);
}

#[test]
fn drop_position_in_order_preserves_unlisted_entries_and_handles_empty() {
    let order = vec!["a".to_string(), "future".to_string(), "b".to_string()];
    let midpoints = [("a", 20.0), ("b", 60.0)];
    assert_eq!(drop_position_in_order(&order, &midpoints, "a", 10.0), Some(1));
    assert_eq!(drop_position_in_order(&order, &midpoints, "a", 80.0), Some(2));
    assert_eq!(drop_position_in_order(&order, &midpoints, "b", 10.0), Some(0));
    assert_eq!(drop_position_in_order(&order, &[("a", 20.0)], "a", 10.0), None);
}

#[test]
fn auto_scroll_step_and_drag_threshold_respect_boundaries() {
    assert_eq!(auto_scroll_step(100.0, 100.0, 300.0), -AUTO_SCROLL_STEP_PX);
    assert_eq!(auto_scroll_step(131.9, 100.0, 300.0), -AUTO_SCROLL_STEP_PX);
    assert_eq!(auto_scroll_step(132.0, 100.0, 300.0), 0);
    assert_eq!(auto_scroll_step(200.0, 100.0, 300.0), 0);
    assert_eq!(auto_scroll_step(268.0, 100.0, 300.0), 0);
    assert_eq!(auto_scroll_step(268.1, 100.0, 300.0), AUTO_SCROLL_STEP_PX);
    assert_eq!(auto_scroll_step(300.0, 100.0, 300.0), AUTO_SCROLL_STEP_PX);

    assert!(!exceeds_drag_threshold(100.0, 104.9));
    assert!(!exceeds_drag_threshold(100.0, 95.1));
    assert!(exceeds_drag_threshold(100.0, 105.0));
    assert!(exceeds_drag_threshold(100.0, 95.0));
}

fn ids(values: &[&str]) -> Vec<String> { values.iter().map(|value| (*value).to_string()).collect() }

#[test]
fn move_item_handles_empty_single_same_out_of_bounds_and_valid_moves() {
    assert_eq!(move_item(&ids(&[]), 0, 0), None);
    assert_eq!(move_item(&ids(&["a"]), 0, 0), None);
    assert_eq!(move_item(&ids(&["a"]), 0, 1), None);
    assert_eq!(move_item(&ids(&["a", "b", "c"]), 1, 1), None);
    assert_eq!(move_item(&ids(&["a", "b", "c"]), 3, 0), None);
    assert_eq!(move_item(&ids(&["a", "b", "c"]), 0, 3), None);

    assert_eq!(move_item(&ids(&["a", "b", "c"]), 0, 1), Some(ids(&["b", "a", "c"])));
    assert_eq!(move_item(&ids(&["a", "b", "c"]), 0, 2), Some(ids(&["b", "c", "a"])));
    assert_eq!(move_item(&ids(&["a", "b", "c"]), 2, 0), Some(ids(&["c", "a", "b"])));
    assert_eq!(move_item(&ids(&["a", "b", "c"]), 2, 1), Some(ids(&["a", "c", "b"])));
}

#[test]
fn keyboard_reorder_action_maps_supported_keys() {
    assert_eq!(keyboard_reorder_action(" "), Some(KeyboardReorderAction::ToggleGrab));
    assert_eq!(keyboard_reorder_action("Enter"), Some(KeyboardReorderAction::ToggleGrab));
    assert_eq!(keyboard_reorder_action("ArrowUp"), Some(KeyboardReorderAction::MoveUp));
    assert_eq!(keyboard_reorder_action("ArrowDown"), Some(KeyboardReorderAction::MoveDown));
    assert_eq!(keyboard_reorder_action("Escape"), Some(KeyboardReorderAction::Cancel));
    assert_eq!(keyboard_reorder_action("Tab"), None);
    assert_eq!(keyboard_reorder_action("ArrowLeft"), None);
}

#[test]
fn keyboard_move_in_order_respects_list_boundaries_and_unknown_items() {
    let empty = ids(&[]);
    assert_eq!(keyboard_move_in_order(&empty, &empty, "a", KeyboardReorderAction::MoveUp), None);
    let single = ids(&["a"]);
    assert_eq!(keyboard_move_in_order(&single, &single, "a", KeyboardReorderAction::MoveUp), None);
    assert_eq!(keyboard_move_in_order(&single, &single, "a", KeyboardReorderAction::MoveDown), None);

    let list = ids(&["a", "b", "c"]);
    assert_eq!(keyboard_move_in_order(&list, &list, "a", KeyboardReorderAction::MoveUp), None);
    assert_eq!(keyboard_move_in_order(&list, &list, "c", KeyboardReorderAction::MoveDown), None);
    assert_eq!(keyboard_move_in_order(&list, &list, "missing", KeyboardReorderAction::MoveDown), None);
    assert_eq!(keyboard_move_in_order(&list, &list, "b", KeyboardReorderAction::ToggleGrab), None);
    assert_eq!(keyboard_move_in_order(&list, &list, "b", KeyboardReorderAction::Cancel), None);

    assert_eq!(keyboard_move_in_order(&list, &list, "b", KeyboardReorderAction::MoveUp), Some(ids(&["b", "a", "c"])));
    assert_eq!(keyboard_move_in_order(&list, &list, "b", KeyboardReorderAction::MoveDown), Some(ids(&["a", "c", "b"])));
    assert_eq!(keyboard_move_in_order(&list, &list, "a", KeyboardReorderAction::MoveDown), Some(ids(&["b", "a", "c"])));
    assert_eq!(keyboard_move_in_order(&list, &list, "c", KeyboardReorderAction::MoveUp), Some(ids(&["a", "c", "b"])));
}

#[test]
fn reorder_by_midpoints_handles_start_middle_end_unchanged_and_unknown() {
    let order = ids(&["a", "b", "c"]);
    let midpoints = [("a", 20.0), ("b", 60.0), ("c", 100.0)];

    assert_eq!(reorder_by_midpoints(&order, &midpoints, "c", 10.0), Some(ids(&["c", "a", "b"])));
    assert_eq!(reorder_by_midpoints(&order, &midpoints, "a", 80.0), Some(ids(&["b", "a", "c"])));
    assert_eq!(reorder_by_midpoints(&order, &midpoints, "a", 120.0), Some(ids(&["b", "c", "a"])));
    assert_eq!(reorder_by_midpoints(&order, &midpoints, "a", 10.0), None);
    assert_eq!(reorder_by_midpoints(&order, &midpoints, "b", 55.0), None);
    assert_eq!(reorder_by_midpoints(&order, &midpoints, "c", 120.0), None);
    assert_eq!(reorder_by_midpoints(&order, &midpoints, "missing", 10.0), None);
}

#[test]
fn rebase_drag_original_updates_when_dragged_present_and_clears_when_missing() {
    let next = ids(&["c", "b", "d"]);
    assert_eq!(rebase_drag_original("b", &next), Some(ids(&["c", "b", "d"])));
    assert_eq!(rebase_drag_original("a", &next), None);
    assert_eq!(rebase_drag_original("b", &ids(&[])), None);
}

#[test]
fn scrollable_overflow_y_recognizes_auto_and_scroll() {
    assert!(is_scrollable_overflow_y("auto"));
    assert!(is_scrollable_overflow_y("scroll"));
    assert!(is_scrollable_overflow_y(" auto"));
    assert!(is_scrollable_overflow_y("scroll "));
    assert!(is_scrollable_overflow_y("  auto  "));
    assert!(!is_scrollable_overflow_y(""));
    assert!(!is_scrollable_overflow_y("AUTO"));
    assert!(!is_scrollable_overflow_y("auto scroll"));
    assert!(!is_scrollable_overflow_y("visible"));
    assert!(!is_scrollable_overflow_y("hidden"));
    assert!(!is_scrollable_overflow_y("clip"));
}

#[test]
fn scroll_cache_needs_resolve_only_when_unresolved_or_disconnected() {
    assert!(scroll_cache_needs_resolve(false, false, false));
    assert!(scroll_cache_needs_resolve(false, false, true));
    assert!(scroll_cache_needs_resolve(false, true, true));
    assert!(!scroll_cache_needs_resolve(true, false, false));
    assert!(!scroll_cache_needs_resolve(true, false, true));
    assert!(!scroll_cache_needs_resolve(true, true, true));
    assert!(scroll_cache_needs_resolve(true, true, false));
}

#[test]
fn has_explicit_scroll_ref_detects_configured_ref() {
    let options = std::rc::Rc::new(std::cell::RefCell::new(PointerReorderOptions::default()));
    assert!(!has_explicit_scroll_ref(&options));
    let options = std::rc::Rc::new(std::cell::RefCell::new(PointerReorderOptions {
        scroll_ref: Some(NodeRef::default()),
        ..Default::default()
    }));
    assert!(has_explicit_scroll_ref(&options));
}

#[test]
fn keyboard_move_in_order_skips_and_preserves_unlisted_entries() {
    let order = ids(&["lead_future", "a", "mid_future", "b", "tail_future"]);
    let shown = ["a", "b"];

    assert_eq!(keyboard_move_in_order(&order, &shown, "a", KeyboardReorderAction::MoveUp), None);
    assert_eq!(keyboard_move_in_order(&order, &shown, "b", KeyboardReorderAction::MoveDown), None);
    assert_eq!(keyboard_move_in_order(&order, &shown, "mid_future", KeyboardReorderAction::MoveDown), None);
    assert_eq!(keyboard_move_in_order(&order, &shown, "a", KeyboardReorderAction::ToggleGrab), None);

    assert_eq!(
        keyboard_move_in_order(&order, &shown, "b", KeyboardReorderAction::MoveUp),
        Some(ids(&["lead_future", "b", "a", "mid_future", "tail_future"])),
    );
    assert_eq!(
        keyboard_move_in_order(&order, &shown, "a", KeyboardReorderAction::MoveDown),
        Some(ids(&["lead_future", "mid_future", "b", "a", "tail_future"])),
    );
}

fn id_set(values: &[&str]) -> std::collections::HashSet<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

#[test]
fn effective_drag_block_uses_selection_only_when_grabbed_is_selected() {
    let order = ids(&["a", "b", "c", "d", "e"]);
    assert_eq!(effective_drag_block(&order, Some(&id_set(&["b", "d"])), "b"), ids(&["b", "d"]));
    assert_eq!(effective_drag_block(&order, Some(&id_set(&["b", "d"])), "d"), ids(&["b", "d"]));
    assert_eq!(effective_drag_block(&order, Some(&id_set(&["b", "d"])), "a"), ids(&["a"]));
    assert_eq!(effective_drag_block(&order, Some(&id_set(&[])), "a"), ids(&["a"]));
    assert_eq!(effective_drag_block(&order, None, "c"), ids(&["c"]));
    // Selected ids that are not in the order never join the block.
    assert_eq!(effective_drag_block(&order, Some(&id_set(&["b", "missing"])), "b"), ids(&["b"]));
}

#[test]
fn move_block_with_gaps_moves_as_one_contiguous_block() {
    let order = ids(&["a", "b", "c", "d", "e"]);
    let block = ids(&["b", "d"]);
    assert_eq!(move_block(&order, &block, 0), Some(ids(&["b", "d", "a", "c", "e"])));
    assert_eq!(move_block(&order, &block, 1), Some(ids(&["a", "b", "d", "c", "e"])));
    assert_eq!(move_block(&order, &block, 2), Some(ids(&["a", "c", "b", "d", "e"])));
    assert_eq!(move_block(&order, &block, 3), Some(ids(&["a", "c", "e", "b", "d"])));
    assert_eq!(move_block(&order, &block, 4), None);
    assert_eq!(move_block(&order, &[], 0), None);
    assert_eq!(move_block(&order, &ids(&["b", "missing"]), 0), None);
    assert_eq!(move_block(&order, &ids(&["b", "b"]), 0), None);
    // Already contiguous at the insertion point: unchanged.
    assert_eq!(move_block(&order, &ids(&["b", "c"]), 1), None);
    assert_eq!(move_block(&ids(&["a"]), &ids(&["a"]), 0), None);
}

#[test]
fn move_block_to_position_top_and_bottom_clamp_and_report_unchanged() {
    let order = ids(&["a", "b", "c", "d", "e"]);
    let block = ids(&["b", "d"]);
    assert_eq!(move_block_to_position(&order, &block, 1), Some(ids(&["b", "d", "a", "c", "e"])));
    assert_eq!(move_block_to_position(&order, &block, 0), Some(ids(&["b", "d", "a", "c", "e"])));
    assert_eq!(move_block_to_position(&order, &block, 2), Some(ids(&["a", "b", "d", "c", "e"])));
    assert_eq!(move_block_to_position(&order, &block, 4), Some(ids(&["a", "c", "e", "b", "d"])));
    assert_eq!(move_block_to_position(&order, &block, 99), Some(ids(&["a", "c", "e", "b", "d"])));
    assert_eq!(move_block_to_top(&order, &block), Some(ids(&["b", "d", "a", "c", "e"])));
    assert_eq!(move_block_to_bottom(&order, &block), Some(ids(&["a", "c", "e", "b", "d"])));
    assert_eq!(move_block_to_top(&order, &ids(&["a", "b"])), None);
    assert_eq!(move_block_to_bottom(&order, &ids(&["d", "e"])), None);
    assert_eq!(move_block_to_position(&order, &ids(&["a", "b", "c", "d", "e", "x"]), 1), None);
}

#[test]
fn reorder_block_by_midpoints_ignores_every_block_midpoint() {
    let order = ids(&["a", "b", "c", "d", "e"]);
    let midpoints = [("a", 20.0), ("b", 60.0), ("c", 100.0), ("d", 140.0), ("e", 180.0)];
    let block = ids(&["b", "d"]);

    assert_eq!(reorder_block_by_midpoints(&order, &midpoints, &block, 5.0), Some(ids(&["b", "d", "a", "c", "e"])));
    assert_eq!(reorder_block_by_midpoints(&order, &midpoints, &block, 70.0), Some(ids(&["a", "b", "d", "c", "e"])));
    assert_eq!(reorder_block_by_midpoints(&order, &midpoints, &block, 150.0), Some(ids(&["a", "c", "b", "d", "e"])));
    assert_eq!(reorder_block_by_midpoints(&order, &midpoints, &block, 500.0), Some(ids(&["a", "c", "e", "b", "d"])));
    // An all-block page has no drop target.
    let only_block = [("b", 60.0), ("d", 140.0)];
    assert_eq!(reorder_block_by_midpoints(&order, &only_block, &block, 500.0), None);
}

#[test]
fn reorder_block_by_midpoints_preserves_unlisted_rows() {
    // Only b and d are rendered (one page); a, c, e are unlisted here.
    let order = ids(&["a", "b", "c", "d", "e", "f"]);
    let midpoints = [("b", 20.0), ("d", 60.0), ("f", 100.0)];
    let block = ids(&["b", "d"]);
    assert_eq!(
        reorder_block_by_midpoints(&order, &midpoints, &block, 500.0),
        Some(ids(&["a", "c", "e", "f", "b", "d"]))
    );
    // Above every rendered row the block lands before the first non-block
    // rendered row (f); unlisted rows before it keep their place.
    assert_eq!(reorder_block_by_midpoints(&order, &midpoints, &block, 5.0), Some(ids(&["a", "c", "e", "b", "d", "f"])));
}

#[test]
fn keyboard_move_block_up_and_down_with_gaps() {
    let order = ids(&["a", "b", "c", "d", "e"]);
    let block = ids(&["b", "d"]);
    assert_eq!(
        keyboard_move_block_in_order(&order, &order, &block, KeyboardReorderAction::MoveUp),
        Some(ids(&["b", "d", "a", "c", "e"])),
    );
    assert_eq!(
        keyboard_move_block_in_order(&order, &order, &block, KeyboardReorderAction::MoveDown),
        Some(ids(&["a", "c", "e", "b", "d"])),
    );
    assert_eq!(keyboard_move_block_in_order(&order, &order, &ids(&["a", "c"]), KeyboardReorderAction::MoveUp), None,);
    assert_eq!(keyboard_move_block_in_order(&order, &order, &ids(&["d", "e"]), KeyboardReorderAction::MoveDown), None,);
    assert_eq!(keyboard_move_block_in_order(&order, &order, &block, KeyboardReorderAction::ToggleGrab), None);
    assert_eq!(keyboard_move_block_in_order(&order, &order, &block, KeyboardReorderAction::Cancel), None);
    assert_eq!(keyboard_move_block_in_order(&order, &order, &[], KeyboardReorderAction::MoveUp), None);
}

#[test]
fn keyboard_move_block_with_rows_on_another_page() {
    // Shown rows are one page; the block rows on other pages keep their
    // relative order and unshown rows stay in place, like single-row moves.
    let order = ids(&["a", "b", "c", "d", "e"]);
    let block = ids(&["b", "d"]);

    let shown_with_top_neighbor = ["a", "b", "c", "d"];
    assert_eq!(
        keyboard_move_block_in_order(&order, &shown_with_top_neighbor, &block, KeyboardReorderAction::MoveUp),
        Some(ids(&["b", "d", "a", "c", "e"])),
    );

    let shown_with_bottom_neighbor = ["b", "c", "d", "e"];
    assert_eq!(
        keyboard_move_block_in_order(&order, &shown_with_bottom_neighbor, &block, KeyboardReorderAction::MoveDown),
        Some(ids(&["a", "c", "e", "b", "d"])),
    );

    // At a page edge there is no shown neighbor to swap with.
    let page_without_neighbors = ["b", "c", "d"];
    assert_eq!(
        keyboard_move_block_in_order(&order, &page_without_neighbors, &block, KeyboardReorderAction::MoveUp),
        None,
    );
    assert_eq!(
        keyboard_move_block_in_order(&order, &page_without_neighbors, &block, KeyboardReorderAction::MoveDown),
        None,
    );
    // A block fully on another page cannot be keyboard-moved from this page.
    assert_eq!(
        keyboard_move_block_in_order(&order, &page_without_neighbors, &ids(&["e"]), KeyboardReorderAction::MoveUp),
        None
    );
}

#[test]
fn block_moves_on_a_3000_item_order_are_exact() {
    let order: Vec<String> = (0..3000).map(|idx| idx.to_string()).collect();
    let block = vec!["1000".to_string(), "2000".to_string()];

    let to_top = move_block_to_top(&order, &block).expect("move to top");
    assert_eq!(to_top.len(), 3000);
    assert_eq!(&to_top[..4], ["1000", "2000", "0", "1"]);
    assert_eq!(to_top[1001], "999");
    assert_eq!(to_top[1002], "1001");

    let to_bottom = move_block_to_bottom(&order, &block).expect("move to bottom");
    assert_eq!(&to_bottom[2998..], ["1000", "2000"]);
    assert_eq!(to_bottom[2997], "2999");

    let to_position = move_block_to_position(&order, &block, 1500).expect("move to position");
    assert_eq!(to_position[1499], "1000");
    assert_eq!(to_position[1500], "2000");
    assert_eq!(to_position[1501], "1500");

    let grabbed_not_selected = effective_drag_block(&order, Some(&id_set(&["1000", "2000"])), "5");
    assert_eq!(grabbed_not_selected, ["5"]);
}

#[test]
fn effective_scroll_bottom_clamps_to_sticky_overlay_top() {
    assert_eq!(effective_scroll_bottom(400.0, None), 400.0);
    assert_eq!(effective_scroll_bottom(400.0, Some(348.0)), 348.0);
    assert_eq!(effective_scroll_bottom(400.0, Some(400.0)), 400.0);
    assert_eq!(effective_scroll_bottom(400.0, Some(450.0)), 400.0);
}
