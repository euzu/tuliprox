use super::*;
use shared::model::{PlaylistItemType, UiItemExplorerMeta, UiOverrideState, XtreamCluster};
use std::sync::Arc;

fn make_item(
    vid: u32,
    pid: &str,
    name: &str,
    title: &str,
    group: &str,
    item_type: PlaylistItemType,
) -> Rc<UiPlaylistItem> {
    Rc::new(UiPlaylistItem {
        virtual_id: vid,
        provider_id: Arc::from(pid),
        name: Arc::from(name),
        title: Arc::from(title),
        group: Arc::from(group),
        item_type,
        xtream_cluster: match item_type {
            PlaylistItemType::Live => XtreamCluster::Live,
            PlaylistItemType::Video => XtreamCluster::Video,
            _ => XtreamCluster::Series,
        },
        input_name: Arc::from("src"),
        explorer_meta: Some(UiItemExplorerMeta {
            override_state: UiOverrideState { edited: false, pending: false, ambiguous: false },
            chno: Some(vid * 100),
            ..Default::default()
        }),
        ..Default::default()
    })
}

fn live(vid: u32, pid: &str, name: &str) -> Rc<UiPlaylistItem> {
    make_item(vid, pid, name, name, "News", PlaylistItemType::Live)
}

#[test]
fn numbering_patches_follow_explorer_sort_order() {
    let items = vec![live(2, "b", "Beta"), live(1, "a", "Alpha")];
    let sorted = sorted_selection(&items, Some(ExplorerSort::Name), false);
    let patches = build_numbering_patches(&sorted, &[10, 11]);
    assert_eq!(patches.iter().map(|patch| patch.id.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
    assert_eq!(patches[0].patch.chno, Some(OverrideFieldOp::Set(10)));
    assert_eq!(patches[1].patch.chno, Some(OverrideFieldOp::Set(11)));
}

#[test]
fn used_numbers_excludes_the_selection() {
    let items = vec![live(1, "a", "Alpha"), live(2, "b", "Beta"), live(3, "c", "Gamma")];
    let selected: HashSet<u32> = HashSet::from([1]);
    assert_eq!(used_numbers(&items, &selected), BTreeSet::from([200, 300]));
}

#[test]
fn range_and_group_selection_are_exact() {
    assert_eq!(range_vids(&[10, 20, 30, 40], 20, 40), vec![20, 30, 40]);
    assert_eq!(range_vids(&[10, 20, 30, 40], 40, 20), vec![20, 30, 40]);
    assert_eq!(range_vids(&[10, 20, 30], 99, 20), Vec::<u32>::new());
    let items = vec![
        make_item(1, "a", "A", "A", "News", PlaylistItemType::Live),
        make_item(2, "b", "B", "B", "Sport", PlaylistItemType::Live),
        make_item(3, "c", "C", "C", "News", PlaylistItemType::Live),
    ];
    assert_eq!(group_vids(&items, "News"), vec![1, 3]);
    assert_eq!(group_vids(&items, "Missing"), Vec::<u32>::new());
}

#[test]
fn hidden_ids_come_from_stored_entries() {
    let entries = vec![
        OverrideEntryDto {
            input: None,
            kind: OverrideItemKind::Live,
            id: "a".to_string(),
            hint: None,
            fields: BTreeMap::from([("hidden".to_string(), serde_json::Value::Bool(true))]),
        },
        OverrideEntryDto {
            input: None,
            kind: OverrideItemKind::Live,
            id: "b".to_string(),
            hint: None,
            fields: BTreeMap::from([("hidden".to_string(), serde_json::Value::Bool(false))]),
        },
        OverrideEntryDto {
            input: None,
            kind: OverrideItemKind::Live,
            id: "c".to_string(),
            hint: None,
            fields: BTreeMap::new(),
        },
    ];
    assert_eq!(
        hidden_item_keys(&entries, "src"),
        HashSet::from([("src".to_string(), OverrideItemKind::Live, "a".to_string())])
    );
    // A target-file entry carries its own parent input.
    let target_entries = vec![OverrideEntryDto {
        input: Some("other".to_string()),
        kind: OverrideItemKind::Live,
        id: "a".to_string(),
        hint: None,
        fields: BTreeMap::from([("hidden".to_string(), serde_json::Value::Bool(true))]),
    }];
    assert_eq!(
        hidden_item_keys(&target_entries, "src"),
        HashSet::from([("other".to_string(), OverrideItemKind::Live, "a".to_string())])
    );
}

#[test]
fn undo_capture_keeps_only_the_wanted_entries() {
    let entry = |input: Option<&str>, id: &str, name: &str| OverrideEntryDto {
        input: input.map(str::to_string),
        kind: OverrideItemKind::Live,
        id: id.to_string(),
        hint: None,
        fields: BTreeMap::from([("name".to_string(), serde_json::Value::String(name.to_string()))]),
    };
    let entries = vec![entry(None, "a", "Alpha"), entry(Some("src"), "b", "Beta"), entry(Some("src"), "c", "Gamma")];
    let wanted: HashSet<(String, &'static str, String)> = HashSet::from([("src".to_string(), "live", "b".to_string())]);
    let mut out = HashMap::new();
    collect_wanted_entries(&entries, "fallback", &wanted, &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(
        out.get(&("src".to_string(), "live", "b".to_string())).cloned(),
        Some(BTreeMap::from([("name".to_string(), serde_json::Value::String("Beta".to_string()))]))
    );
}

#[test]
fn undo_patch_restores_exact_previous_overrides() {
    let patch = ItemOverridePatch {
        name: Some(OverrideFieldOp::Set("New".to_string())),
        chno: Some(OverrideFieldOp::Set(9)),
        hidden: Some(OverrideFieldOp::Set(true)),
        logo: Some(OverrideFieldOp::Set("https://logo.example/new.png".to_string())),
        ..Default::default()
    };
    let fields = BTreeMap::from([
        ("name".to_string(), serde_json::Value::String("Old".to_string())),
        ("chno".to_string(), serde_json::json!(7)),
        ("logo".to_string(), serde_json::Value::Null),
    ]);
    let previous = previous_patch_from_entry(&fields, &patch);
    assert_eq!(previous.name, Some(OverrideFieldOp::Set("Old".to_string())));
    assert_eq!(previous.chno, Some(OverrideFieldOp::Set(7)));
    assert_eq!(previous.logo, Some(OverrideFieldOp::Clear));
    assert_eq!(previous.hidden, Some(OverrideFieldOp::Reset), "a field without an override resets on undo");
}

#[test]
fn rewrite_preview_skips_empty_results_and_writes_both_vod_fields() {
    let live_items = vec![live(1, "a", "News [HD]"), live(2, "b", "Sport")];
    let spec = NameRewriteSpecDto::Regex { pattern: r"^(.*) \[HD\]$".to_string(), replacement: "$1".to_string() };
    let (applied, skipped) = build_rewrite_patches(&live_items, &spec).expect("valid regex");
    assert_eq!(applied.len(), 2);
    assert_eq!(applied[0].index, 0);
    assert_eq!(applied[0].patch.name, Some(OverrideFieldOp::Set("News".to_string())));
    assert_eq!(applied[0].patch.title, None);
    assert_eq!(
        applied[1].patch.name,
        Some(OverrideFieldOp::Set("Sport".to_string())),
        "no match keeps the value unchanged"
    );
    assert_eq!(skipped, Vec::<String>::new());

    let wipe = NameRewriteSpecDto::Regex { pattern: r"^.*$".to_string(), replacement: String::new() };
    let (applied, skipped) = build_rewrite_patches(&live_items, &wipe).expect("valid regex");
    assert_eq!(applied.len(), 0);
    assert_eq!(skipped, vec!["News [HD]".to_string(), "Sport".to_string()]);

    let vod_items = vec![make_item(5, "v", "Movie Name", "Movie Title", "Films", PlaylistItemType::Video)];
    let prefix = NameRewriteSpecDto::Prefix { prefix: "DE: ".to_string() };
    let (applied, skipped) = build_rewrite_patches(&vod_items, &prefix).expect("prefix spec");
    assert_eq!(skipped, Vec::<String>::new());
    assert_eq!(applied[0].patch.title, Some(OverrideFieldOp::Set("DE: Movie Title".to_string())));
    assert_eq!(applied[0].patch.name, Some(OverrideFieldOp::Set("DE: Movie Name".to_string())));

    let bad = NameRewriteSpecDto::Regex { pattern: "(".to_string(), replacement: "x".to_string() };
    let err = build_rewrite_patches(&live_items, &bad).expect_err("invalid regex must fail");
    assert_eq!(err.message_key, "error.bulk_invalid_regex");
}

#[test]
fn epg_and_hidden_patches_are_exact() {
    let items = vec![live(1, "a", "Alpha"), live(2, "b", "Beta")];
    let proposals = vec![
        EpgProposalDto {
            input: "src".to_string(),
            kind: OverrideItemKind::Live,
            id: "a".to_string(),
            name: "Alpha".to_string(),
            epg_channel_id: Some("alpha.tv".to_string()),
            score: Some(100),
            exact: true,
        },
        EpgProposalDto {
            input: "src".to_string(),
            kind: OverrideItemKind::Live,
            id: "b".to_string(),
            name: "Beta".to_string(),
            epg_channel_id: None,
            score: None,
            exact: false,
        },
    ];
    let patches = build_epg_patches(&items, &proposals, &[true, true]);
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0].id, "a");
    assert_eq!(patches[0].patch.epg_channel_id, Some(OverrideFieldOp::Set("alpha.tv".to_string())));
    assert_eq!(build_epg_patches(&items, &proposals, &[false, true]).len(), 0);

    let hidden = build_hidden_patches(&items, true);
    assert_eq!(hidden.len(), 2);
    assert_eq!(hidden[1].patch.hidden, Some(OverrideFieldOp::Set(true)));
    assert_eq!(build_hidden_patches(&items, false)[0].patch.hidden, Some(OverrideFieldOp::Set(false)));
}

#[test]
fn epg_patches_match_proposals_by_item_key_not_position() {
    let items = vec![live(1, "a", "Alpha"), live(2, "b", "Beta")];
    let proposal = |input: &str, id: &str, epg: Option<&str>| EpgProposalDto {
        input: input.to_string(),
        kind: OverrideItemKind::Live,
        id: id.to_string(),
        name: id.to_string(),
        epg_channel_id: epg.map(str::to_string),
        score: Some(90),
        exact: false,
    };
    // Reversed proposal order: each item must get its own proposal.
    let proposals = vec![proposal("src", "b", Some("beta.tv")), proposal("src", "a", Some("alpha.tv"))];
    let patches = build_epg_patches(&items, &proposals, &[true, true]);
    assert_eq!(patches.len(), 2);
    assert_eq!(patches[0].id, "a");
    assert_eq!(patches[0].patch.epg_channel_id, Some(OverrideFieldOp::Set("alpha.tv".to_string())));
    assert_eq!(patches[1].id, "b");
    assert_eq!(patches[1].patch.epg_channel_id, Some(OverrideFieldOp::Set("beta.tv".to_string())));
    // A proposal from another input never applies, even with the same id.
    let foreign = vec![proposal("other", "a", Some("alpha.tv")), proposal("src", "b", Some("beta.tv"))];
    let patches = build_epg_patches(&items, &foreign, &[true, true]);
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0].id, "b");
}

#[test]
fn patch_matching_requires_the_same_input_kind_and_id() {
    let item = live(1, "42", "Alpha");
    let patch = |input: &str, kind: OverrideItemKind, id: &str| ItemPatchDto {
        input: Some(input.to_string()),
        kind,
        id: id.to_string(),
        patch: ItemOverridePatch::default(),
        hint: None,
    };
    assert!(patch_matches_item(&patch("src", OverrideItemKind::Live, "42"), &item));
    assert!(!patch_matches_item(&patch("other", OverrideItemKind::Live, "42"), &item), "same id, other input");
    assert!(!patch_matches_item(&patch("src", OverrideItemKind::Vod, "42"), &item), "same id, other kind");
    assert!(!patch_matches_item(&patch("src", OverrideItemKind::Live, "43"), &item), "other id");
}

#[test]
fn bulk_error_keys_never_pass_raw_text_to_the_translator() {
    assert_eq!(bulk_error_translation_key("conflict").as_deref(), Some("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION"));
    assert_eq!(bulk_error_translation_key("validation").as_deref(), Some("LABEL.VALIDATION"));
    assert_eq!(bulk_error_translation_key("LABEL.EXPLORER_BULK_HIDE").as_deref(), Some("LABEL.EXPLORER_BULK_HIDE"));
    assert_eq!(bulk_error_translation_key("server exploded"), None);
    assert_eq!(bulk_error_translation_key(""), None);
}

#[test]
fn hidden_overlay_unhides_after_the_input_layer() {
    let entry = |id: &str, hidden: Option<serde_json::Value>| OverrideEntryDto {
        input: None,
        kind: OverrideItemKind::Live,
        id: id.to_string(),
        hint: None,
        fields: hidden.map_or_else(BTreeMap::new, |value| BTreeMap::from([("hidden".to_string(), value)])),
    };
    let mut keys = hidden_item_keys(
        &[
            entry("a", Some(serde_json::Value::Bool(true))),
            entry("b", Some(serde_json::Value::Bool(true))),
            entry("c", Some(serde_json::Value::Bool(true))),
        ],
        "src",
    );
    apply_hidden_overlay(
        &mut keys,
        &[
            entry("a", Some(serde_json::Value::Bool(false))),
            entry("b", Some(serde_json::Value::Null)),
            entry("c", None),
            entry("d", Some(serde_json::Value::Bool(true))),
        ],
        "src",
    );
    assert_eq!(
        keys,
        HashSet::from([
            ("src".to_string(), OverrideItemKind::Live, "c".to_string()),
            ("src".to_string(), OverrideItemKind::Live, "d".to_string()),
        ])
    );
}

#[test]
fn undo_emission_clears_the_stale_snapshot_after_a_failed_capture() {
    let patch = || ItemPatchDto {
        input: Some("src".to_string()),
        kind: OverrideItemKind::Live,
        id: "a".to_string(),
        patch: ItemOverridePatch::default(),
        hint: None,
    };
    assert_eq!(undo_after_save(None, true), Some(None));
    assert_eq!(undo_after_save(Some(vec![patch()]), true), Some(Some(vec![patch()])));
    assert_eq!(undo_after_save(None, false), None);
    assert_eq!(undo_after_save(Some(vec![patch()]), false), None);
}

#[test]
fn partial_input_save_reconciles_succeeded_inputs_and_filters_undo() {
    let p_a = ItemPatchDto {
        input: Some("input-a".to_string()),
        kind: OverrideItemKind::Live,
        id: "1".to_string(),
        patch: ItemOverridePatch { chno: Some(OverrideFieldOp::Set(10)), ..Default::default() },
        hint: None,
    };
    let p_b = ItemPatchDto {
        input: Some("input-b".to_string()),
        kind: OverrideItemKind::Live,
        id: "2".to_string(),
        patch: ItemOverridePatch { chno: Some(OverrideFieldOp::Set(11)), ..Default::default() },
        hint: None,
    };
    let u_a = ItemPatchDto {
        patch: ItemOverridePatch { chno: Some(OverrideFieldOp::Reset), ..Default::default() },
        ..p_a.clone()
    };
    let u_b = ItemPatchDto {
        patch: ItemOverridePatch { chno: Some(OverrideFieldOp::Reset), ..Default::default() },
        ..p_b.clone()
    };
    let outcome = SavePatchSetsOutcome {
        succeeded_inputs: HashSet::from(["input-a".to_string()]),
        target_saved: false,
        errors: vec!["MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION".to_string()],
    };
    let (saved, undo, err) = reconcile_bulk_apply_outcome(
        OverrideScopeDto::Input,
        &[p_a.clone(), p_b.clone()],
        Some(vec![u_a.clone(), u_b.clone()]),
        &outcome,
    );
    assert_eq!(saved, vec![p_a]);
    assert_eq!(undo, Some(Some(vec![u_a])));
    assert_eq!(err.as_deref(), Some("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION"));
    assert_eq!(outcome.remaining_patches(OverrideScopeDto::Input, std::slice::from_ref(&u_b)), vec![u_b]);
}

#[test]
fn captured_revisions_are_reused_for_save_and_provenance_skips_non_visible_and_set_patches() {
    let captured = HashMap::from([("input-a".to_string(), "rev-42".to_string())]);
    assert_eq!(resolve_save_revision(&captured, "input-a"), Some("rev-42"));
    assert_eq!(resolve_save_revision(&captured, "input-b"), None);

    let hide_patch = ItemOverridePatch { hidden: Some(OverrideFieldOp::Set(true)), ..Default::default() };
    assert!(!patch_touches_visible_item_fields(&hide_patch));
    assert!(!item_needs_provider_provenance(&hide_patch, OverrideScopeDto::Input, Some(1), None));

    let set_chno = ItemOverridePatch { chno: Some(OverrideFieldOp::Set(5)), ..Default::default() };
    assert!(patch_touches_visible_item_fields(&set_chno));
    assert!(!item_needs_provider_provenance(&set_chno, OverrideScopeDto::Input, Some(1), None));

    // Reset on a field covered by target_override (in Input scope) or input_override (in Target scope)
    // skips get_override_item; an uncovered Reset requires it.
    let reset_name = ItemOverridePatch { name: Some(OverrideFieldOp::Reset), ..Default::default() };
    let item = live(1, "42", "Alpha");
    let target_entries = entry_fields_map(
        &[OverrideEntryDto {
            input: Some("src".to_string()),
            kind: OverrideItemKind::Live,
            id: "42".to_string(),
            hint: None,
            fields: BTreeMap::from([("name".to_string(), serde_json::Value::String("TargetName".to_string()))]),
        }],
        "target",
    );
    let prov = provenance_from_override_files(OverrideScopeDto::Input, Some(&target_entries), None, &item);
    assert!(!item_needs_provider_provenance(&reset_name, OverrideScopeDto::Input, Some(1), prov.as_ref()));
    assert!(item_needs_provider_provenance(&reset_name, OverrideScopeDto::Input, Some(1), None));

    let input_prov = provenance_from_override_files(OverrideScopeDto::Target, None, Some(&target_entries), &item);
    assert!(!item_needs_provider_provenance(&reset_name, OverrideScopeDto::Target, Some(1), input_prov.as_ref()));
    assert!(item_needs_provider_provenance(&reset_name, OverrideScopeDto::Target, Some(1), None));
}

#[test]
fn cached_entries_are_isolated_by_scope_even_when_input_and_target_share_a_name() {
    let mut item_with_main_input =
        (*make_item(1, "42", "Original", "Original", "News", PlaylistItemType::Live)).clone();
    item_with_main_input.input_name = Arc::from("main");
    let item_rc = Rc::new(item_with_main_input);

    // Input-scope Set with an input override cached under "main" must not shadow itself as target.
    let set_patch =
        ItemOverridePatch { name: Some(OverrideFieldOp::Set("EditedName".to_string())), ..Default::default() };
    let input_cached = HashMap::from([(
        (OverrideScopeDto::Input, "main".to_string()),
        vec![OverrideEntryDto {
            input: Some("main".to_string()),
            kind: OverrideItemKind::Live,
            id: "42".to_string(),
            hint: None,
            fields: BTreeMap::from([("name".to_string(), serde_json::Value::String("InputOld".to_string()))]),
        }],
    )]);
    let (patched, warning) = futures::executor::block_on(patch_items_with_provenance_using(
        vec![(&item_rc, &set_patch)],
        OverrideScopeDto::Input,
        Some(1),
        Some("main"),
        Some(&input_cached),
        ImdbRatingSource::Provider,
        |_, _| async { Ok(None) },
        |_, _, _, _| async { Ok(None) },
    ));
    assert_eq!(warning, None);
    assert_eq!(patched[0].name.as_ref(), "EditedName");

    // Target-scope Reset with a target override cached under "main" must read the input layer instead.
    let reset_patch = ItemOverridePatch { name: Some(OverrideFieldOp::Reset), ..Default::default() };
    let target_cached = HashMap::from([(
        (OverrideScopeDto::Target, "main".to_string()),
        vec![OverrideEntryDto {
            input: Some("main".to_string()),
            kind: OverrideItemKind::Live,
            id: "42".to_string(),
            hint: None,
            fields: BTreeMap::from([("name".to_string(), serde_json::Value::String("TargetOld".to_string()))]),
        }],
    )]);
    let (reset_patched, reset_warning) = futures::executor::block_on(patch_items_with_provenance_using(
        vec![(&item_rc, &reset_patch)],
        OverrideScopeDto::Target,
        Some(1),
        Some("main"),
        Some(&target_cached),
        ImdbRatingSource::Provider,
        |scope, name| async move {
            assert_eq!(scope, OverrideScopeDto::Input);
            assert_eq!(name, "main");
            Ok(Some(OverrideFileDto {
                revision: "1".to_string(),
                entries: vec![OverrideEntryDto {
                    input: Some("main".to_string()),
                    kind: OverrideItemKind::Live,
                    id: "42".to_string(),
                    hint: None,
                    fields: BTreeMap::from([("name".to_string(), serde_json::Value::String("InputLayer".to_string()))]),
                }],
                field_errors: Vec::new(),
                parse_error: None,
                schema_error: None,
            }))
        },
        |_, _, _, _| async { panic!("input layer already covers name") },
    ));
    assert_eq!(reset_warning, None);
    assert_eq!(reset_patched[0].name.as_ref(), "InputLayer");
}

#[test]
fn bulk_provenance_fetches_bound_in_flight_requests() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct YieldOnce(bool);
    impl Future for YieldOnce {
        type Output = ();
        fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
            if self.0 {
                std::task::Poll::Ready(())
            } else {
                self.0 = true;
                cx.waker().wake_by_ref();
                std::task::Poll::Pending
            }
        }
    }

    let items: Vec<Rc<UiPlaylistItem>> = (1..=25).map(|i| live(i, &format!("id-{i}"), &format!("Name {i}"))).collect();
    let patch = ItemOverridePatch { name: Some(OverrideFieldOp::Reset), ..Default::default() };
    let pairs: Vec<(&Rc<UiPlaylistItem>, &ItemOverridePatch)> = items.iter().map(|it| (it, &patch)).collect();
    let in_flight = Rc::new(AtomicUsize::new(0));
    let peak = Rc::new(AtomicUsize::new(0));
    let (patched, warning) = futures::executor::block_on(patch_items_with_provenance_using(
        pairs,
        OverrideScopeDto::Input,
        Some(1),
        Some("target"),
        None,
        ImdbRatingSource::Provider,
        |_, _| async { Ok(None) },
        |_input, _kind, id, _tgt| {
            let in_flight = Rc::clone(&in_flight);
            let peak = Rc::clone(&peak);
            async move {
                let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(current, Ordering::SeqCst);
                YieldOnce(false).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                Ok(Some(OverrideProvenanceDto {
                    provider: Some(shared::model::ItemFieldsDto { name: format!("Prov-{id}"), ..Default::default() }),
                    input_override: None,
                    target_override: None,
                    processed: None,
                    pending_per_target: Vec::new(),
                    ambiguous: false,
                }))
            }
        },
    ));
    assert_eq!(warning, None);
    assert_eq!(patched.len(), 25);
    assert_eq!(patched[24].name.as_ref(), "Prov-id-25");
    assert!(peak.load(Ordering::SeqCst) <= 12, "peak concurrency {} exceeded limit 12", peak.load(Ordering::SeqCst));
}
