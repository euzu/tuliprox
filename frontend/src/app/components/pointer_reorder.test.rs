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
    assert!(!is_scrollable_overflow_y("visible"));
    assert!(!is_scrollable_overflow_y("hidden"));
    assert!(!is_scrollable_overflow_y("clip"));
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

#[test]
fn effective_scroll_bottom_clamps_to_sticky_overlay_top() {
    assert_eq!(effective_scroll_bottom(400.0, None), 400.0);
    assert_eq!(effective_scroll_bottom(400.0, Some(348.0)), 348.0);
    assert_eq!(effective_scroll_bottom(400.0, Some(400.0)), 400.0);
    assert_eq!(effective_scroll_bottom(400.0, Some(450.0)), 400.0);
}
