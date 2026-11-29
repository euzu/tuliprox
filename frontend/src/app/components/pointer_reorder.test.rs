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
