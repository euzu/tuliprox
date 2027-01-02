use super::*;

#[test]
fn anchored_guide_cursor_preserves_unseen_programmes_even_after_first_item_prunes() {
    let items: Vec<tuliprox_channels::TvPlayoutItem> = (0..5)
        .map(|i| tuliprox_channels::TvPlayoutItem {
            candidate_id: format!("show-{i}"),
            kind: TvItemKind::Scheduled,
            start_utc_ms: 1_000_000 + i * 600_000,
            duration_ms: 600_000,
            schedule_index: Some(0),
        })
        .collect();
    let videos = HashMap::new();
    let anchor = 1_000_000;
    let page1 = paginate_guide_items(
        "tv::Prime",
        "Prime".to_string(),
        None,
        anchor,
        1,
        0,
        2,
        None,
        &slice_guide_items(&items, &videos, anchor, None, 1),
    );
    assert_eq!(page1.items.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(), vec!["show-0", "show-1"]);
    assert!(page1.items[0].is_current);

    // show-0 ends and is pruned before the operator clicks Next.
    let cursor = page1.items.last().expect("page1 last").stop_utc_ms;
    let live_now = 1_650_000;
    let page2 = paginate_guide_items(
        "tv::Prime",
        "Prime".to_string(),
        None,
        live_now,
        1,
        2,
        2,
        Some(cursor),
        &slice_guide_items(&items[1..], &videos, live_now, Some(anchor), 1),
    );
    assert_eq!(
        page2.items.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(),
        vec!["show-2", "show-3"],
        "cursor paging must not skip show-2 when show-0 disappears"
    );
    assert_eq!(page2.offset, 1);
    assert_eq!(page2.total, 4);
}
