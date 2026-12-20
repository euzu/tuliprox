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
fn numbering_reuse_checks_the_current_catalog_when_skipping_used() {
    // make_item numbers are vid * 100 in explorer_meta.
    let items = vec![live(1, "a", "Alpha"), live(2, "b", "Beta")];
    let selected: HashSet<u32> = HashSet::from([2]);
    assert!(!numbering_reuse_still_free(&[100], &items, &selected, true), "100 was taken by an unselected row");
    assert!(numbering_reuse_still_free(&[300], &items, &selected, true), "a still-free planned number stays");
    assert!(numbering_reuse_still_free(&[100], &items, &selected, false), "without Skip used reuse is unchecked");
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
        hidden_item_keys(&entries, "src", &HashMap::new()),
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
        hidden_item_keys(&target_entries, "src", &HashMap::new()),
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
    collect_wanted_entries(&entries, "fallback", &wanted, &HashMap::new(), &mut out);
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
    let (applied, skipped) =
        build_rewrite_patches_scoped(&live_items, &spec, OverrideScopeDto::Target, &[]).expect("valid regex");
    assert_eq!(applied.len(), 1, "an unchanged rewrite creates no override");
    assert_eq!(applied[0].index, 0);
    assert_eq!(applied[0].patch.name, Some(OverrideFieldOp::Set("News".to_string())));
    assert_eq!(applied[0].patch.title, None);
    assert_eq!(skipped, Vec::<String>::new(), "unchanged is distinct from rejected-as-empty");

    let wipe = NameRewriteSpecDto::Regex { pattern: r"^.*$".to_string(), replacement: String::new() };
    let (applied, skipped) =
        build_rewrite_patches_scoped(&live_items, &wipe, OverrideScopeDto::Target, &[]).expect("valid regex");
    assert_eq!(applied.len(), 0);
    assert_eq!(skipped, vec!["News [HD]".to_string(), "Sport".to_string()]);

    let vod_items = vec![make_item(5, "v", "Movie Name", "Movie Title", "Films", PlaylistItemType::Video)];
    let prefix = NameRewriteSpecDto::Prefix { prefix: "DE: ".to_string() };
    let (applied, skipped) =
        build_rewrite_patches_scoped(&vod_items, &prefix, OverrideScopeDto::Target, &[]).expect("prefix spec");
    assert_eq!(skipped, Vec::<String>::new());
    assert_eq!(applied[0].patch.title, Some(OverrideFieldOp::Set("DE: Movie Title".to_string())));
    assert_eq!(applied[0].patch.name, Some(OverrideFieldOp::Set("DE: Movie Name".to_string())));

    // VOD fields compare independently: a match on the name alone
    // creates no title override.
    let mixed_vod = vec![make_item(6, "v", "Movie [HD]", "Movie Title", "Films", PlaylistItemType::Video)];
    let (applied, skipped) =
        build_rewrite_patches_scoped(&mixed_vod, &spec, OverrideScopeDto::Target, &[]).expect("valid regex");
    assert_eq!(skipped, Vec::<String>::new());
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0].patch.name, Some(OverrideFieldOp::Set("Movie".to_string())));
    assert_eq!(applied[0].patch.title, None, "the unchanged title gets no override");

    let bad = NameRewriteSpecDto::Regex { pattern: "(".to_string(), replacement: "x".to_string() };
    let err = build_rewrite_patches_scoped(&live_items, &bad, OverrideScopeDto::Target, &[])
        .expect_err("invalid regex must fail");
    assert_eq!(err.message_key, "error.bulk_invalid_regex");
}

#[test]
fn rewrite_preview_starts_from_scope_effective_values() {
    let fields = |name: &str| shared::model::ItemFieldsDto {
        name: name.to_string(),
        title: name.to_string(),
        group: "News".to_string(),
        logo: None,
        logo_small: None,
        epg_channel_id: None,
        chno: 0,
        parent_code: String::new(),
        audio_track: String::new(),
        time_shift: String::new(),
        rec: String::new(),
        rating: None,
    };
    // Displayed catalog name is the processed "Target Alpha"; the
    // provider name underneath the input scope is "Alpha".
    let items = vec![live(1, "a", "Target Alpha")];
    let provenance = OverrideProvenanceDto {
        provider: Some(fields("Alpha")),
        input_override: None,
        target_override: None,
        processed: Some(fields("Target Alpha")),
        pending_per_target: Vec::new(),
        ambiguous: false,
        override_layers_unreadable: false,
    };
    let spec = NameRewriteSpecDto::Prefix { prefix: "New ".to_string() };

    let (applied, _) =
        build_rewrite_patches_scoped(&items, &spec, OverrideScopeDto::Input, &[Some(provenance.clone())])
            .expect("prefix spec");
    assert_eq!(
        applied[0].patch.name,
        Some(OverrideFieldOp::Set("New Alpha".to_string())),
        "input scope rewrites the provider value verification resolves"
    );

    let (applied, _) =
        build_rewrite_patches_scoped(&items, &spec, OverrideScopeDto::Target, &[Some(provenance.clone())])
            .expect("prefix spec");
    assert_eq!(
        applied[0].patch.name,
        Some(OverrideFieldOp::Set("New Target Alpha".to_string())),
        "target scope rewrites the processed value"
    );

    let saved = OverrideProvenanceDto {
        target_override: Some(BTreeMap::from([("name".to_string(), serde_json::Value::String("Saved".to_string()))])),
        ..provenance
    };
    let (applied, _) =
        build_rewrite_patches_scoped(&items, &spec, OverrideScopeDto::Target, &[Some(saved)]).expect("prefix spec");
    assert_eq!(
        applied[0].patch.name,
        Some(OverrideFieldOp::Set("New Saved".to_string())),
        "target scope rewrites the saved target layer over the processed value"
    );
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
            threshold: 0,
        },
        EpgProposalDto {
            input: "src".to_string(),
            kind: OverrideItemKind::Live,
            id: "b".to_string(),
            name: "Beta".to_string(),
            epg_channel_id: None,
            score: None,
            exact: false,
            threshold: 0,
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
        threshold: 0,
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
    assert_eq!(
        bulk_error_translation_key("error.bulk_rewrite_mismatch").as_deref(),
        Some("error.bulk_rewrite_mismatch")
    );
    assert_eq!(bulk_error_translation_key("server exploded"), None);
    assert_eq!(bulk_error_translation_key("error."), None);
    assert_eq!(bulk_error_translation_key("error.Bad Key"), None);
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
        &HashMap::new(),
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
        &HashMap::new(),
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
fn hidden_overlay_uses_only_the_last_target_entry_per_key() {
    // None is a non-empty entry without a hidden field; empty
    // entries never shadow and have their own test.
    let entry = |id: &str, hidden: Option<serde_json::Value>| OverrideEntryDto {
        input: None,
        kind: OverrideItemKind::Live,
        id: id.to_string(),
        hint: None,
        fields: match hidden {
            Some(value) => BTreeMap::from([("hidden".to_string(), value)]),
            None => BTreeMap::from([("name".to_string(), serde_json::Value::String(id.to_string()))]),
        },
    };
    let mut keys = HashSet::new();
    apply_hidden_overlay(
        &mut keys,
        &[
            entry("a", Some(serde_json::Value::Bool(true))),
            entry("a", None),
            entry("b", None),
            entry("b", Some(serde_json::Value::Bool(true))),
        ],
        "src",
        &HashMap::new(),
    );
    assert!(
        !keys.contains(&("src".to_string(), OverrideItemKind::Live, "a".to_string())),
        "the last entry for a omits hidden, so the overlay adds nothing: {keys:?}"
    );
    assert!(
        keys.contains(&("src".to_string(), OverrideItemKind::Live, "b".to_string())),
        "the last entry for b hides it: {keys:?}"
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
        saved_revisions: HashMap::from([("input-a".to_string(), "rev-a-new".to_string())]),
        errors_by_file: BTreeMap::from([(
            "input-b".to_string(),
            "MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION".to_string(),
        )]),
    };
    let (saved, undo, err) = reconcile_bulk_apply_outcome(
        OverrideScopeDto::Input,
        &[p_a.clone(), p_b.clone()],
        Some(vec![u_a.clone(), u_b.clone()]),
        &outcome,
    );
    assert_eq!(saved, vec![p_a]);
    assert_eq!(
        undo,
        Some(Some(UndoCapturePayload {
            patches: vec![u_a],
            revisions: HashMap::from([("input-a".to_string(), "rev-a-new".to_string())]),
        }))
    );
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
        &HashMap::new(),
    );
    let prov =
        provenance_from_override_files(OverrideScopeDto::Input, Some(&target_entries), None, &item, &HashMap::new());
    assert!(!item_needs_provider_provenance(&reset_name, OverrideScopeDto::Input, Some(1), prov.as_ref()));
    assert!(item_needs_provider_provenance(&reset_name, OverrideScopeDto::Input, Some(1), None));

    let input_prov =
        provenance_from_override_files(OverrideScopeDto::Target, None, Some(&target_entries), &item, &HashMap::new());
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
        &HashMap::new(),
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
        &HashMap::new(),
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
        &HashMap::new(),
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
                    override_layers_unreadable: false,
                }))
            }
        },
    ));
    assert_eq!(warning, None);
    assert_eq!(patched.len(), 25);
    assert_eq!(patched[24].name.as_ref(), "Prov-id-25");
    assert!(peak.load(Ordering::SeqCst) <= 12, "peak concurrency {} exceeded limit 12", peak.load(Ordering::SeqCst));
}

#[test]
fn input_scope_save_preserves_target_row_when_target_provenance_cannot_be_read() {
    let item = make_item(1, "42", "Target Masked Name", "Target Masked Name", "News", PlaylistItemType::Live);
    let patch = ItemOverridePatch { name: Some(OverrideFieldOp::Set("Input Name".to_string())), ..Default::default() };

    // 1. Target override read fails and per-item provenance fails: row must stay unchanged and warn.
    let (patched, warning) = futures::executor::block_on(patch_items_with_provenance_using(
        vec![(&item, &patch)],
        OverrideScopeDto::Input,
        Some(1),
        Some("main"),
        None,
        ImdbRatingSource::Provider,
        &HashMap::new(),
        |_, _| async { Err("target read failed".to_string()) },
        |_, _, _, _| async { Err("item provenance failed".to_string()) },
    ));
    assert_eq!(patched.len(), 1);
    assert_eq!(patched[0].name.as_ref(), "Target Masked Name");
    assert_eq!(warning.as_deref(), Some("MESSAGES.PLAYLIST_EXPLORER.SAVED_REFRESH_FAILED"));

    // 2. Target override DTO reports parse_error: treated as read failure; row stays unchanged.
    let (patched_parse, warning_parse) = futures::executor::block_on(patch_items_with_provenance_using(
        vec![(&item, &patch)],
        OverrideScopeDto::Input,
        Some(1),
        Some("main"),
        None,
        ImdbRatingSource::Provider,
        &HashMap::new(),
        |_, _| async {
            Ok(Some(OverrideFileDto {
                revision: "1".to_string(),
                entries: Vec::new(),
                field_errors: Vec::new(),
                parse_error: Some("invalid yaml".to_string()),
                schema_error: None,
            }))
        },
        |_, _, _, _| async {
            Ok(Some(OverrideProvenanceDto {
                provider: None,
                input_override: None,
                target_override: None,
                processed: None,
                pending_per_target: Vec::new(),
                ambiguous: false,
                override_layers_unreadable: false,
            }))
        },
    ));
    assert_eq!(patched_parse[0].name.as_ref(), "Target Masked Name");
    assert_eq!(warning_parse.as_deref(), Some("MESSAGES.PLAYLIST_EXPLORER.SAVED_REFRESH_FAILED"));

    // 3. Target override DTO reports schema_error: treated as read failure; row stays unchanged.
    let (patched_schema, warning_schema) = futures::executor::block_on(patch_items_with_provenance_using(
        vec![(&item, &patch)],
        OverrideScopeDto::Input,
        Some(1),
        Some("main"),
        None,
        ImdbRatingSource::Provider,
        &HashMap::new(),
        |_, _| async {
            Ok(Some(OverrideFileDto {
                revision: "1".to_string(),
                entries: Vec::new(),
                field_errors: Vec::new(),
                parse_error: None,
                schema_error: Some(99),
            }))
        },
        |_, _, _, _| async { Ok(None) },
    ));
    assert_eq!(patched_schema[0].name.as_ref(), "Target Masked Name");
    assert_eq!(warning_schema.as_deref(), Some("MESSAGES.PLAYLIST_EXPLORER.SAVED_REFRESH_FAILED"));

    // 4. Target override read fails with network error, but per-item lookup recovers target_override:
    //    target value stays protected and row refreshes without warning.
    let (patched_recovered, warning_recovered) = futures::executor::block_on(patch_items_with_provenance_using(
        vec![(&item, &patch)],
        OverrideScopeDto::Input,
        Some(1),
        Some("main"),
        None,
        ImdbRatingSource::Provider,
        &HashMap::new(),
        |_, _| async { Err("target read failed".to_string()) },
        |_, _, _, _| async {
            Ok(Some(OverrideProvenanceDto {
                provider: None,
                input_override: None,
                target_override: Some(BTreeMap::from([(
                    "name".to_string(),
                    serde_json::Value::String("Target Masked Name".to_string()),
                )])),
                processed: None,
                pending_per_target: Vec::new(),
                ambiguous: false,
                override_layers_unreadable: false,
            }))
        },
    ));
    assert_eq!(patched_recovered[0].name.as_ref(), "Target Masked Name");
    assert_eq!(warning_recovered, None);

    // 5. Verified absent target file (Ok(None)) updates the row normally.
    let (patched_absent, warning_absent) = futures::executor::block_on(patch_items_with_provenance_using(
        vec![(&item, &patch)],
        OverrideScopeDto::Input,
        Some(1),
        Some("main"),
        None,
        ImdbRatingSource::Provider,
        &HashMap::new(),
        |_, _| async { Ok(None) },
        |_, _, _, _| async { panic!("verified absent target file needs no per-item lookup") },
    ));
    assert_eq!(patched_absent[0].name.as_ref(), "Input Name");
    assert_eq!(warning_absent, None);

    // 6. Target read fails and the per-item fallback answers, but
    //    its target layer is unreadable: the absent entry is not
    //    verified, so the row stays unchanged and the save warns.
    let (patched_unreadable, warning_unreadable) = futures::executor::block_on(patch_items_with_provenance_using(
        vec![(&item, &patch)],
        OverrideScopeDto::Input,
        Some(1),
        Some("main"),
        None,
        ImdbRatingSource::Provider,
        &HashMap::new(),
        |_, _| async { Err("target read failed".to_string()) },
        |_, _, _, _| async {
            Ok(Some(OverrideProvenanceDto {
                provider: Some(shared::model::ItemFieldsDto {
                    name: "Provider Name".to_string(),
                    ..Default::default()
                }),
                input_override: None,
                target_override: None,
                processed: None,
                pending_per_target: Vec::new(),
                ambiguous: false,
                override_layers_unreadable: true,
            }))
        },
    ));
    assert_eq!(patched_unreadable[0].name.as_ref(), "Target Masked Name");
    assert_eq!(warning_unreadable.as_deref(), Some("MESSAGES.PLAYLIST_EXPLORER.SAVED_REFRESH_FAILED"));
}

#[test]
fn retry_keeps_completed_inputs_separate_revalidates_failed_items_and_retains_undo() {
    let mut item_a = (*make_item(1, "1", "Alpha", "Alpha", "News", PlaylistItemType::Live)).clone();
    item_a.input_name = Arc::from("input-a");
    let item_a = Rc::new(item_a);
    let mut item_b = (*make_item(2, "2", "Beta", "Beta", "News", PlaylistItemType::Live)).clone();
    item_b.input_name = Arc::from("input-b");
    let item_b = Rc::new(item_b);

    let spec = NameRewriteSpecDto::Prefix { prefix: "DE: ".to_string() };
    let (applied, _) =
        build_rewrite_patches_scoped(&[item_a.clone(), item_b.clone()], &spec, OverrideScopeDto::Input, &[])
            .expect("valid");
    let p_a = make_patch_dto(&item_a, applied[0].patch.clone());
    let p_b = make_patch_dto(&item_b, applied[1].patch.clone());
    let u_a = ItemPatchDto {
        patch: ItemOverridePatch { name: Some(OverrideFieldOp::Reset), ..Default::default() },
        ..p_a.clone()
    };
    let u_b = ItemPatchDto {
        patch: ItemOverridePatch { name: Some(OverrideFieldOp::Reset), ..Default::default() },
        ..p_b.clone()
    };

    let outcome_1 = SavePatchSetsOutcome {
        succeeded_inputs: HashSet::from(["input-a".to_string()]),
        target_saved: false,
        saved_revisions: HashMap::from([("input-a".to_string(), "rev-a1".to_string())]),
        errors_by_file: BTreeMap::from([(
            "input-b".to_string(),
            "MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION".to_string(),
        )]),
    };
    let (saved_1, undo_1, _) = reconcile_bulk_apply_outcome(
        OverrideScopeDto::Input,
        &[p_a.clone(), p_b.clone()],
        Some(vec![u_a.clone(), u_b.clone()]),
        &outcome_1,
    );
    let remaining_1 = outcome_1.remaining_patches(OverrideScopeDto::Input, &[p_a.clone(), p_b.clone()]);
    assert_eq!(remaining_1, vec![p_b.clone()]);

    let mut retry = BulkToolRetryState::default();
    retry.record_attempt(BulkTool::Rewrite, &saved_1, remaining_1, undo_1, None, RetryParamSnapshot::Other);

    // After input-a saved locally, item_a now carries "DE: Alpha" in the catalog.
    let mut item_a_updated = (*item_a).clone();
    item_a_updated.name = Arc::from("DE: Alpha");
    let catalog = vec![Rc::new(item_a_updated), item_b.clone()];
    let remaining_items = retry.remaining_items(BulkTool::Rewrite, &catalog);
    assert_eq!(remaining_items.len(), 1);
    assert_eq!(remaining_items[0].input_name.as_ref(), "input-b");

    // Revalidate failed items: empty rewrite result on failed item is rejected before sending.
    let bad_spec = NameRewriteSpecDto::Regex { pattern: "^.*$".to_string(), replacement: String::new() };
    assert_eq!(
        revalidate_retry_patches(
            &retry.failed_patches,
            &remaining_items,
            Some(&bad_spec),
            OverrideScopeDto::Input,
            &[]
        ),
        Err("error.bulk_empty_result".to_string())
    );

    // Valid spec revalidates only input-b, never touching input-a again.
    let (retry_patches, retry_items) =
        revalidate_retry_patches(&retry.failed_patches, &remaining_items, Some(&spec), OverrideScopeDto::Input, &[])
            .expect("valid retry");
    assert_eq!(retry_patches.len(), 1);
    assert_eq!(retry_patches[0].input.as_deref(), Some("input-b"));
    assert_eq!(retry_items.len(), 1);

    // A second failed attempt preserves the original undo entries for input-a.
    assert_eq!(merge_undo_payloads(retry.retained_undo.clone(), None), retry.retained_undo);

    // When input-b finally saves, retained undo keeps input-a's original patch+revision and merges input-b's.
    let outcome_2 = SavePatchSetsOutcome {
        succeeded_inputs: HashSet::from(["input-b".to_string()]),
        target_saved: false,
        saved_revisions: HashMap::from([("input-b".to_string(), "rev-b1".to_string())]),
        errors_by_file: BTreeMap::new(),
    };
    let (_, undo_2, _) =
        reconcile_bulk_apply_outcome(OverrideScopeDto::Input, &retry_patches, Some(vec![u_b.clone()]), &outcome_2);
    let combined =
        merge_undo_payloads(retry.retained_undo.clone(), undo_2).expect("combined emission").expect("payload");
    assert_eq!(combined.patches, vec![u_a, u_b]);
    assert_eq!(
        combined.revisions,
        HashMap::from([("input-a".to_string(), "rev-a1".to_string()), ("input-b".to_string(), "rev-b1".to_string())])
    );
}

#[test]
fn retained_undo_drops_when_a_retry_saves_into_the_same_file() {
    let payload = |file: &str, rev: &str| UndoCapturePayload {
        patches: Vec::new(),
        revisions: HashMap::from([(file.to_string(), rev.to_string())]),
    };
    assert_eq!(
        merge_undo_payloads(Some(Some(payload("input-a", "rev-a1"))), Some(Some(payload("input-a", "rev-a2")))),
        Some(None),
        "a later save in the same file must not re-arm the older inverses"
    );
    let merged =
        merge_undo_payloads(Some(Some(payload("input-a", "rev-a1"))), Some(Some(payload("input-b", "rev-b1"))))
            .expect("emission")
            .expect("payload");
    assert_eq!(merged.revisions.len(), 2, "disjoint files still merge");
}

#[test]
fn rewrite_preview_shows_each_changed_field_with_its_own_before_value() {
    let item = make_item(1, "42", "Movie [HD]", "Movie Title", "News", PlaylistItemType::Video);
    let name_only = ItemOverridePatch { name: Some(OverrideFieldOp::Set("Movie".to_string())), ..Default::default() };
    let pairs = rewrite_preview_pairs(&item, OverrideScopeDto::Input, None, &name_only);
    assert_eq!(
        pairs,
        vec![("name", "Movie [HD]".to_string(), "Movie".to_string())],
        "a name-only patch previews the name change, not the title"
    );

    let both = ItemOverridePatch {
        name: Some(OverrideFieldOp::Set("Movie".to_string())),
        title: Some(OverrideFieldOp::Set("Film".to_string())),
        ..Default::default()
    };
    let pairs = rewrite_preview_pairs(&item, OverrideScopeDto::Input, None, &both);
    assert_eq!(
        pairs,
        vec![
            ("title", "Movie Title".to_string(), "Film".to_string()),
            ("name", "Movie [HD]".to_string(), "Movie".to_string()),
        ],
        "both changed fields preview with their own before values"
    );
}

#[test]
fn retry_without_any_saved_row_still_counts_as_attempted() {
    let patch = ItemPatchDto {
        input: Some("input-a".to_string()),
        kind: OverrideItemKind::Live,
        id: "1".to_string(),
        patch: ItemOverridePatch { name: Some(OverrideFieldOp::Set("DE: Alpha".to_string())), ..Default::default() },
        hint: None,
    };
    let mut retry = BulkToolRetryState::default();
    retry.record_attempt(BulkTool::Rewrite, &[], vec![patch], None, None, RetryParamSnapshot::Other);
    assert!(!retry.is_active_for(BulkTool::Rewrite), "no row completed in the first attempt");
    assert!(retry.retry_attempted_for(BulkTool::Rewrite), "recorded failures still refresh provenance on retry");
    assert!(!retry.retry_attempted_for(BulkTool::Number), "another tool does not inherit the attempt");
}

#[test]
fn retry_revalidation_stops_when_the_rewrite_changed() {
    let item = make_item(1, "1", "Alpha", "Alpha", "News", PlaylistItemType::Live);
    let spec = NameRewriteSpecDto::Prefix { prefix: "DE: ".to_string() };
    let (applied, _) =
        build_rewrite_patches_scoped(std::slice::from_ref(&item), &spec, OverrideScopeDto::Input, &[]).expect("valid");
    let confirmed = make_patch_dto(&item, applied[0].patch.clone());
    let fields = |name: &str| shared::model::ItemFieldsDto {
        name: name.to_string(),
        title: name.to_string(),
        group: "News".to_string(),
        logo: None,
        logo_small: None,
        epg_channel_id: None,
        chno: 0,
        parent_code: String::new(),
        audio_track: String::new(),
        time_shift: String::new(),
        rec: String::new(),
        rating: None,
    };
    // Another editor renamed the provider value between attempts:
    // the rebuilt rewrite no longer matches the confirmed plan.
    let changed = OverrideProvenanceDto {
        provider: Some(fields("Changed")),
        input_override: None,
        target_override: None,
        processed: None,
        pending_per_target: Vec::new(),
        ambiguous: false,
        override_layers_unreadable: false,
    };
    let err = revalidate_retry_patches(
        std::slice::from_ref(&confirmed),
        std::slice::from_ref(&item),
        Some(&spec),
        OverrideScopeDto::Input,
        &[Some(changed)],
    )
    .expect_err("a changed rewrite must stop for reconfirmation");
    assert_eq!(err, "error.bulk_rewrite_mismatch");

    // The first attempt committed but its response was lost: the
    // base already reads the confirmed value, so the retry must
    // not apply the relative rewrite a second time.
    let applied_item = make_item(1, "1", "DE: Alpha", "DE: Alpha", "News", PlaylistItemType::Live);
    let already = OverrideProvenanceDto {
        provider: Some(fields("DE: Alpha")),
        input_override: None,
        target_override: None,
        processed: None,
        pending_per_target: Vec::new(),
        ambiguous: false,
        override_layers_unreadable: false,
    };
    let (patches, _items) = revalidate_retry_patches(
        std::slice::from_ref(&confirmed),
        std::slice::from_ref(&applied_item),
        Some(&spec),
        OverrideScopeDto::Input,
        &[Some(already)],
    )
    .expect("already applied needs no second save");
    assert!(patches.is_empty(), "the relative rewrite must not run twice: {patches:?}");

    // The empty retry result settles the dialog only when a first
    // attempt was recorded; a first attempt that produced no
    // patches must not close as already applied.
    let mut retry = BulkToolRetryState::default();
    retry.record_attempt(BulkTool::Rewrite, &[], vec![confirmed], None, None, RetryParamSnapshot::Other);
    assert!(
        already_applied_retry_settles(patches.is_empty(), retry.retry_attempted_for(BulkTool::Rewrite)),
        "a retry that needs no second write settles as already applied"
    );
    assert!(
        !already_applied_retry_settles(
            patches.is_empty(),
            BulkToolRetryState::default().retry_attempted_for(BulkTool::Rewrite)
        ),
        "empty patches without a recorded attempt do not settle"
    );
    assert!(
        !already_applied_retry_settles(false, retry.retry_attempted_for(BulkTool::Rewrite)),
        "a retry with patches left still saves them"
    );
}

#[test]
fn epg_confirm_is_disabled_unless_at_least_one_accepted_proposal_matches_selection() {
    let items = vec![live(1, "a", "Alpha"), live(2, "b", "Beta")];
    let unmatched = EpgProposalsResponseDto {
        threshold: 80,
        proposals: vec![EpgProposalDto {
            input: "src".to_string(),
            kind: OverrideItemKind::Live,
            id: "a".to_string(),
            name: "Alpha".to_string(),
            epg_channel_id: None,
            score: None,
            exact: false,
            threshold: 0,
        }],
        guide_truncated: false,
    };
    assert!(epg_apply_disabled(Some(&unmatched), &items, &[true], false));

    let matched = EpgProposalsResponseDto {
        threshold: 80,
        proposals: vec![EpgProposalDto {
            input: "src".to_string(),
            kind: OverrideItemKind::Live,
            id: "a".to_string(),
            name: "Alpha".to_string(),
            epg_channel_id: Some("alpha.tv".to_string()),
            score: Some(95),
            exact: true,
            threshold: 0,
        }],
        guide_truncated: false,
    };
    assert!(!epg_apply_disabled(Some(&matched), &items, &[true], false));
    assert!(epg_apply_disabled(Some(&matched), &items, &[false], false), "deselected proposals disable Confirm");
    assert!(epg_apply_disabled(Some(&matched), &items, &[true], true), "saving disables Confirm");

    let foreign = EpgProposalsResponseDto {
        threshold: 80,
        proposals: vec![EpgProposalDto {
            input: "other-src".to_string(),
            kind: OverrideItemKind::Live,
            id: "a".to_string(),
            name: "Alpha".to_string(),
            epg_channel_id: Some("alpha.tv".to_string()),
            score: Some(95),
            exact: true,
            threshold: 0,
        }],
        guide_truncated: false,
    };
    assert!(epg_apply_disabled(Some(&foreign), &items, &[true], false), "non-matching selection disables Confirm");
}

#[test]
fn undo_uses_committed_revisions_and_keeps_conflicts_without_rebasing() {
    let mut item_a = (*make_item(1, "1", "NewA", "NewA", "News", PlaylistItemType::Live)).clone();
    item_a.input_name = Arc::from("input-a");
    let item_a = Rc::new(item_a);
    let mut item_b = (*make_item(2, "2", "NewB", "NewB", "News", PlaylistItemType::Live)).clone();
    item_b.input_name = Arc::from("input-b");
    let item_b = Rc::new(item_b);

    let u_a = ItemPatchDto {
        input: Some("input-a".to_string()),
        kind: OverrideItemKind::Live,
        id: "1".to_string(),
        patch: ItemOverridePatch { name: Some(OverrideFieldOp::Set("OldA".to_string())), ..Default::default() },
        hint: None,
    };
    let u_b = ItemPatchDto {
        input: Some("input-b".to_string()),
        kind: OverrideItemKind::Live,
        id: "2".to_string(),
        patch: ItemOverridePatch { name: Some(OverrideFieldOp::Set("OldB".to_string())), ..Default::default() },
        hint: None,
    };

    let snapshot = UndoSnapshot {
        id: 7,
        scope: OverrideScopeDto::Input,
        target_name: None,
        patches: vec![u_a.clone(), u_b.clone()],
        revisions: HashMap::from([
            ("input-a".to_string(), "rev-a-post".to_string()),
            ("input-b".to_string(), "rev-b-post".to_string()),
        ]),
    };

    let seen_requests = Rc::new(std::cell::RefCell::new(Vec::<(String, String)>::new()));
    let fetched_files = Rc::new(std::cell::RefCell::new(Vec::<(OverrideScopeDto, String, usize)>::new()));
    let outcome = futures::executor::block_on(apply_undo_snapshot_with(
        &snapshot,
        &[item_a, item_b],
        None,
        None,
        ImdbRatingSource::Provider,
        &HashMap::new(),
        {
            let fetched_files = Rc::clone(&fetched_files);
            let seen_requests = Rc::clone(&seen_requests);
            move |scope, name| {
                fetched_files.borrow_mut().push((scope, name.clone(), seen_requests.borrow().len()));
                async move {
                    Ok(Some(OverrideFileDto {
                        revision: "rev-b-newer".to_string(),
                        entries: vec![OverrideEntryDto {
                            input: Some(name),
                            kind: OverrideItemKind::Live,
                            id: "2".to_string(),
                            hint: None,
                            fields: BTreeMap::from([(
                                "name".to_string(),
                                serde_json::Value::String("OtherB".to_string()),
                            )]),
                        }],
                        ..Default::default()
                    }))
                }
            }
        },
        {
            let seen_requests = Rc::clone(&seen_requests);
            move |req| {
                seen_requests.borrow_mut().push((req.name.clone(), req.base_revision.clone()));
                async move {
                    if req.name == "input-a" {
                        Ok("rev-a-undone".to_string())
                    } else {
                        Err("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION".to_string())
                    }
                }
            }
        },
        |_, _, _, _| async { Ok(None) },
    ));

    assert_eq!(
        *seen_requests.borrow(),
        vec![("input-a".to_string(), "rev-a-post".to_string()), ("input-b".to_string(), "rev-b-post".to_string()),]
    );
    assert_eq!(*fetched_files.borrow(), vec![(OverrideScopeDto::Input, "input-b".to_string(), 2)]);
    assert_eq!(outcome.patched.len(), 1);
    assert_eq!(outcome.patched[0].name.as_ref(), "OldA");
    assert_eq!(outcome.remaining_patches, vec![u_b]);
    assert_eq!(outcome.error.as_deref(), Some("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION"));
}

#[test]
fn undo_error_reports_still_remaining_file_after_first_file_settles() {
    let mut item_a = (*make_item(1, "1", "NewA", "NewA", "News", PlaylistItemType::Live)).clone();
    item_a.input_name = Arc::from("input-a");
    let item_a = Rc::new(item_a);
    let mut item_b = (*make_item(2, "2", "NewB", "NewB", "News", PlaylistItemType::Live)).clone();
    item_b.input_name = Arc::from("input-b");
    let item_b = Rc::new(item_b);

    let u_a = ItemPatchDto {
        input: Some("input-a".to_string()),
        kind: OverrideItemKind::Live,
        id: "1".to_string(),
        patch: ItemOverridePatch { name: Some(OverrideFieldOp::Set("OldA".to_string())), ..Default::default() },
        hint: None,
    };
    let u_b = ItemPatchDto {
        input: Some("input-b".to_string()),
        kind: OverrideItemKind::Live,
        id: "2".to_string(),
        patch: ItemOverridePatch { name: Some(OverrideFieldOp::Set("OldB".to_string())), ..Default::default() },
        hint: None,
    };
    let snapshot = UndoSnapshot {
        id: 8,
        scope: OverrideScopeDto::Input,
        target_name: None,
        patches: vec![u_a.clone(), u_b.clone()],
        revisions: HashMap::from([
            ("input-a".to_string(), "rev-a-post".to_string()),
            ("input-b".to_string(), "rev-b-post".to_string()),
        ]),
    };
    let outcome = futures::executor::block_on(apply_undo_snapshot_with(
        &snapshot,
        &[item_a, item_b],
        None,
        None,
        ImdbRatingSource::Provider,
        &HashMap::new(),
        |_, name| async move {
            let (id, stored) = if name == "input-a" { ("1", "OldA") } else { ("2", "OtherB") };
            Ok(Some(OverrideFileDto {
                revision: "rev-newer".to_string(),
                entries: vec![OverrideEntryDto {
                    input: Some(name),
                    kind: OverrideItemKind::Live,
                    id: id.to_string(),
                    hint: None,
                    fields: BTreeMap::from([("name".to_string(), serde_json::Value::String(stored.to_string()))]),
                }],
                ..Default::default()
            }))
        },
        |req| async move {
            if req.name == "input-a" {
                Err("network failure for input-a".to_string())
            } else {
                Err("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION".to_string())
            }
        },
        |_, _, _, _| async { Ok(None) },
    ));
    assert_eq!(outcome.remaining_patches, vec![u_b]);
    assert_eq!(outcome.patched.len(), 1);
    assert_eq!(outcome.patched[0].name.as_ref(), "OldA");
    assert_eq!(outcome.error.as_deref(), Some("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION"));
}

#[test]
fn undo_settles_when_reload_already_holds_undo_target() {
    let mut item = (*make_item(1, "1", "NewA", "NewA", "News", PlaylistItemType::Live)).clone();
    item.input_name = Arc::from("input-a");
    let item = Rc::new(item);
    let undo_patch = ItemPatchDto {
        input: Some("input-a".to_string()),
        kind: OverrideItemKind::Live,
        id: "1".to_string(),
        patch: ItemOverridePatch { name: Some(OverrideFieldOp::Set("OldA".to_string())), ..Default::default() },
        hint: None,
    };
    let snapshot = UndoSnapshot {
        id: 9,
        scope: OverrideScopeDto::Input,
        target_name: None,
        patches: vec![undo_patch.clone()],
        revisions: HashMap::from([("input-a".to_string(), "rev-post".to_string())]),
    };
    let fetched_files = Rc::new(std::cell::RefCell::new(Vec::<(OverrideScopeDto, String)>::new()));
    let outcome = futures::executor::block_on(apply_undo_snapshot_with(
        &snapshot,
        &[item],
        None,
        None,
        ImdbRatingSource::Provider,
        &HashMap::new(),
        {
            let fetched_files = Rc::clone(&fetched_files);
            move |scope, name| {
                fetched_files.borrow_mut().push((scope, name));
                async move {
                    Ok(Some(OverrideFileDto {
                        revision: "rev-newer".to_string(),
                        entries: vec![OverrideEntryDto {
                            input: Some("input-a".to_string()),
                            kind: OverrideItemKind::Live,
                            id: "1".to_string(),
                            hint: None,
                            fields: BTreeMap::from([(
                                "name".to_string(),
                                serde_json::Value::String("OldA".to_string()),
                            )]),
                        }],
                        ..Default::default()
                    }))
                }
            }
        },
        |_| async { Err("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION".to_string()) },
        |_, _, _, _| async { Ok(None) },
    ));
    assert_eq!(*fetched_files.borrow(), vec![(OverrideScopeDto::Input, "input-a".to_string())]);
    assert_eq!(outcome.remaining_patches, Vec::<ItemPatchDto>::new(), "undo result already on server settles");
    assert_eq!(outcome.patched.len(), 1);
    assert_eq!(outcome.patched[0].name.as_ref(), "OldA");
    assert_eq!(outcome.error, None);
}

#[test]
fn already_applied_patch_matches_set_clear_and_reset_targets() {
    let stored = |pairs: &[(&str, serde_json::Value)]| {
        pairs.iter().map(|(field, value)| (field.to_string(), value.clone())).collect::<BTreeMap<_, _>>()
    };
    let set_name = ItemOverridePatch { name: Some(OverrideFieldOp::Set("Old".to_string())), ..Default::default() };
    assert!(patch_already_applied(&set_name, Some(&stored(&[("name", serde_json::Value::String("Old".to_string()))]))));
    assert!(!patch_already_applied(
        &set_name,
        Some(&stored(&[("name", serde_json::Value::String("Other".to_string()))]))
    ));
    assert!(!patch_already_applied(&set_name, None), "a set target needs a stored value");

    let clear_name = ItemOverridePatch { name: Some(OverrideFieldOp::Clear), ..Default::default() };
    assert!(patch_already_applied(&clear_name, Some(&stored(&[("name", serde_json::Value::Null)]))));
    assert!(!patch_already_applied(&clear_name, None), "a clear target needs a stored null");
    assert!(!patch_already_applied(
        &clear_name,
        Some(&stored(&[("name", serde_json::Value::String("Old".to_string()))]))
    ));

    let reset_name = ItemOverridePatch { name: Some(OverrideFieldOp::Reset), ..Default::default() };
    assert!(patch_already_applied(&reset_name, None), "a reset target matches an absent entry");
    assert!(patch_already_applied(&reset_name, Some(&stored(&[]))));
    assert!(!patch_already_applied(&reset_name, Some(&stored(&[("name", serde_json::Value::Null)]))));

    let mixed = ItemOverridePatch {
        name: Some(OverrideFieldOp::Set("Old".to_string())),
        logo: Some(OverrideFieldOp::Reset),
        ..Default::default()
    };
    assert!(patch_already_applied(&mixed, Some(&stored(&[("name", serde_json::Value::String("Old".to_string()))]))));
    assert!(!patch_already_applied(
        &mixed,
        Some(&stored(&[
            ("name", serde_json::Value::String("Old".to_string())),
            ("logo", serde_json::Value::String("x.png".to_string())),
        ]))
    ));
}

#[test]
fn already_applied_patch_matches_remove_unknown_and_non_string_sets() {
    let stored = |pairs: &[(&str, serde_json::Value)]| {
        pairs.iter().map(|(field, value)| (field.to_string(), value.clone())).collect::<BTreeMap<_, _>>()
    };
    let remove_unknown =
        ItemOverridePatch { remove_unknown: vec!["foo".to_string(), "bar".to_string()], ..Default::default() };
    assert!(patch_already_applied(&remove_unknown, None), "an absent entry settles remove_unknown");
    assert!(patch_already_applied(&remove_unknown, Some(&stored(&[]))));
    assert!(patch_already_applied(
        &remove_unknown,
        Some(&stored(&[("name", serde_json::Value::String("Old".to_string()))]))
    ));
    assert!(!patch_already_applied(
        &remove_unknown,
        Some(&stored(&[("foo", serde_json::Value::String("x".to_string()))]))
    ));
    assert!(!patch_already_applied(&remove_unknown, Some(&stored(&[("bar", serde_json::Value::Bool(true))]))));

    let set_hidden = ItemOverridePatch { hidden: Some(OverrideFieldOp::Set(true)), ..Default::default() };
    assert!(patch_already_applied(&set_hidden, Some(&stored(&[("hidden", serde_json::Value::Bool(true))]))));
    assert!(!patch_already_applied(&set_hidden, Some(&stored(&[("hidden", serde_json::Value::Bool(false))]))));
    assert!(!patch_already_applied(&set_hidden, None), "a bool set target needs a stored value");

    let set_chno = ItemOverridePatch { chno: Some(OverrideFieldOp::Set(7)), ..Default::default() };
    assert!(patch_already_applied(&set_chno, Some(&stored(&[("chno", serde_json::json!(7))]))));
    assert!(!patch_already_applied(&set_chno, Some(&stored(&[("chno", serde_json::json!(8))]))));

    let set_rating = ItemOverridePatch { rating: Some(OverrideFieldOp::Set(4.5)), ..Default::default() };
    assert!(patch_already_applied(&set_rating, Some(&stored(&[("rating", serde_json::json!(4.5))]))));
    assert!(!patch_already_applied(&set_rating, Some(&stored(&[("rating", serde_json::json!(3.5))]))));

    assert!(field_op_matches_stored(
        &serde_json::json!({"op": "set", "value": true}),
        Some(&serde_json::Value::Bool(true))
    ));
    assert!(!field_op_matches_stored(&serde_json::json!({"op": "set", "value": 7}), Some(&serde_json::json!(8))));
    assert!(!field_op_matches_stored(&serde_json::json!({"op": "set", "value": 4.5}), None));
}

#[test]
fn undo_stays_conflicted_when_reload_differs_from_undo_target() {
    let mut item = (*make_item(1, "1", "NewA", "NewA", "News", PlaylistItemType::Live)).clone();
    item.input_name = Arc::from("input-a");
    let item = Rc::new(item);
    let undo_patch = ItemPatchDto {
        input: Some("input-a".to_string()),
        kind: OverrideItemKind::Live,
        id: "1".to_string(),
        patch: ItemOverridePatch { name: Some(OverrideFieldOp::Set("OldA".to_string())), ..Default::default() },
        hint: None,
    };
    let snapshot = UndoSnapshot {
        id: 10,
        scope: OverrideScopeDto::Input,
        target_name: None,
        patches: vec![undo_patch.clone()],
        revisions: HashMap::from([("input-a".to_string(), "rev-post".to_string())]),
    };
    let outcome = futures::executor::block_on(apply_undo_snapshot_with(
        &snapshot,
        &[item],
        None,
        None,
        ImdbRatingSource::Provider,
        &HashMap::new(),
        |_, _| async {
            Ok(Some(OverrideFileDto {
                revision: "rev-newer".to_string(),
                entries: vec![OverrideEntryDto {
                    input: Some("input-a".to_string()),
                    kind: OverrideItemKind::Live,
                    id: "1".to_string(),
                    hint: None,
                    fields: BTreeMap::from([(
                        "name".to_string(),
                        serde_json::Value::String("Intervening".to_string()),
                    )]),
                }],
                ..Default::default()
            }))
        },
        |_| async { Err("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION".to_string()) },
        |_, _, _, _| async { Ok(None) },
    ));
    assert_eq!(outcome.remaining_patches, vec![undo_patch]);
    assert_eq!(outcome.patched.len(), 0);
    assert_eq!(outcome.error.as_deref(), Some("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION"));
}

#[test]
fn undo_reset_only_settles_when_reload_finds_no_file() {
    let mut item = (*make_item(1, "1", "NewA", "NewA", "News", PlaylistItemType::Live)).clone();
    item.input_name = Arc::from("input-a");
    let item = Rc::new(item);
    let undo_patch = ItemPatchDto {
        input: Some("input-a".to_string()),
        kind: OverrideItemKind::Live,
        id: "1".to_string(),
        patch: ItemOverridePatch { name: Some(OverrideFieldOp::Reset), ..Default::default() },
        hint: None,
    };
    let snapshot = UndoSnapshot {
        id: 11,
        scope: OverrideScopeDto::Input,
        target_name: None,
        patches: vec![undo_patch],
        revisions: HashMap::from([("input-a".to_string(), "rev-post".to_string())]),
    };
    let outcome = futures::executor::block_on(apply_undo_snapshot_with(
        &snapshot,
        &[item],
        None,
        None,
        ImdbRatingSource::Provider,
        &HashMap::new(),
        |_, _| async { Ok(None) },
        |_| async { Err("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION".to_string()) },
        |_, _, _, _| async { Ok(None) },
    ));
    assert_eq!(outcome.remaining_patches, Vec::<ItemPatchDto>::new(), "a reset-only undo settles on an absent file");
    assert_eq!(outcome.patched.len(), 1);
    assert_eq!(outcome.error.as_deref(), Some("MESSAGES.PLAYLIST_EXPLORER.SAVED_REFRESH_FAILED"));
}

#[test]
fn undo_set_stays_remaining_when_reload_finds_no_file() {
    let mut item = (*make_item(1, "1", "NewA", "NewA", "News", PlaylistItemType::Live)).clone();
    item.input_name = Arc::from("input-a");
    let item = Rc::new(item);
    let undo_patch = ItemPatchDto {
        input: Some("input-a".to_string()),
        kind: OverrideItemKind::Live,
        id: "1".to_string(),
        patch: ItemOverridePatch { name: Some(OverrideFieldOp::Set("OldA".to_string())), ..Default::default() },
        hint: None,
    };
    let snapshot = UndoSnapshot {
        id: 12,
        scope: OverrideScopeDto::Input,
        target_name: None,
        patches: vec![undo_patch.clone()],
        revisions: HashMap::from([("input-a".to_string(), "rev-post".to_string())]),
    };
    let outcome = futures::executor::block_on(apply_undo_snapshot_with(
        &snapshot,
        &[item],
        None,
        None,
        ImdbRatingSource::Provider,
        &HashMap::new(),
        |_, _| async { Ok(None) },
        |_| async { Err("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION".to_string()) },
        |_, _, _, _| async { Ok(None) },
    ));
    assert_eq!(outcome.remaining_patches, vec![undo_patch], "a set undo stays remaining on an absent file");
    assert_eq!(outcome.patched.len(), 0);
    assert_eq!(outcome.error.as_deref(), Some("MESSAGES.PLAYLIST_EXPLORER.STALE_REVISION"));
}

#[test]
fn epg_preselection_uses_each_proposals_own_threshold() {
    let proposal = |id: &str, threshold: u16| EpgProposalDto {
        input: "src".to_string(),
        kind: OverrideItemKind::Live,
        id: id.to_string(),
        name: id.to_string(),
        epg_channel_id: Some("guide.tv".to_string()),
        score: Some(90),
        exact: false,
        threshold,
    };
    let strict_first = vec![proposal("a", 95), proposal("b", 70)];
    assert_eq!(epg_preselected(&strict_first, false), vec![false, true]);
    let lenient_first = vec![proposal("b", 70), proposal("a", 95)];
    assert_eq!(epg_preselected(&lenient_first, false), vec![true, false], "order must not change preselection");
}

#[test]
fn undo_merge_keeps_newer_bulk_title_for_hidden_only_patch() {
    let captured = live(1, "a", "Alpha");
    let patched = (*captured).clone();
    let mut newer_item = (*live(1, "a", "Alpha")).clone();
    newer_item.name = Arc::from("BulkSaved");
    newer_item.title = Arc::from("BulkSaved");
    let newer = Rc::new(newer_item);
    let merged = merge_undo_patched_onto_current(
        std::slice::from_ref(&captured),
        std::slice::from_ref(&patched),
        std::slice::from_ref(&newer),
    );
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].title.as_ref(), "BulkSaved", "hidden-only undo must not revert the newer title");
}

#[test]
fn undo_merge_applies_fields_the_undo_patch_changed() {
    let captured = live(1, "a", "Alpha");
    let mut patched = (*captured).clone();
    patched.name = Arc::from("Restored");
    let mut newer_item = (*live(1, "a", "Alpha")).clone();
    newer_item.title = Arc::from("BulkSaved");
    let newer = Rc::new(newer_item);
    let merged = merge_undo_patched_onto_current(
        std::slice::from_ref(&captured),
        std::slice::from_ref(&patched),
        std::slice::from_ref(&newer),
    );
    assert_eq!(merged[0].name.as_ref(), "Restored");
    assert_eq!(merged[0].title.as_ref(), "BulkSaved");
}

#[test]
fn undo_merge_keeps_the_newer_value_when_both_changed_the_same_field() {
    let captured = live(1, "a", "Alpha");
    let mut patched = (*captured).clone();
    patched.name = Arc::from("Restored");
    let mut newer_item = (*live(1, "a", "Alpha")).clone();
    newer_item.name = Arc::from("Newer");
    let newer = Rc::new(newer_item);
    let merged = merge_undo_patched_onto_current(
        std::slice::from_ref(&captured),
        std::slice::from_ref(&patched),
        std::slice::from_ref(&newer),
    );
    assert_eq!(merged[0].name.as_ref(), "Newer", "a newer save of the same field wins over the undo value");
}

#[test]
fn retry_reuses_first_attempt_undo_baseline_for_failed_items() {
    let original = ItemPatchDto {
        input: Some("src".to_string()),
        kind: OverrideItemKind::Live,
        id: "b".to_string(),
        patch: ItemOverridePatch { name: Some(OverrideFieldOp::Set("Original".to_string())), ..Default::default() },
        hint: None,
    };
    let mut retry = BulkToolRetryState::default();
    retry.record_attempt(
        BulkTool::Number,
        &[],
        vec![ItemPatchDto {
            input: Some("src".to_string()),
            kind: OverrideItemKind::Live,
            id: "b".to_string(),
            patch: ItemOverridePatch::default(),
            hint: None,
        }],
        None,
        Some(vec![original.clone()]),
        RetryParamSnapshot::Other,
    );
    let failed = vec![ItemPatchDto {
        input: Some("src".to_string()),
        kind: OverrideItemKind::Live,
        id: "b".to_string(),
        patch: ItemOverridePatch::default(),
        hint: None,
    }];
    assert_eq!(retry.undo_patches_for_patches(&failed), Some(vec![original]));
}

#[test]
fn save_completion_releases_saving_only_for_the_current_operation() {
    assert!(save_completion_releases_saving(true));
    assert!(!save_completion_releases_saving(false));
}

#[test]
fn rewrite_apply_stays_disabled_while_provenance_loads() {
    assert!(!rewrite_apply_disabled(true, false, false));
    assert!(rewrite_apply_disabled(true, false, true));
    assert!(rewrite_apply_disabled(true, true, false));
    assert!(rewrite_apply_disabled(false, false, false));
    assert!(rewrite_apply_disabled(false, true, true));
}

#[test]
fn stale_rewrite_fetch_is_not_stored_after_reset() {
    let fetched: Vec<Option<OverrideProvenanceDto>> = vec![None, None];
    assert_eq!(rewrite_fetch_to_store(fetched.clone(), false), None);
    assert_eq!(rewrite_fetch_to_store(fetched.clone(), true), Some(fetched));
}

#[test]
fn retry_restore_uses_fresh_values_and_drops_undo_when_ambiguous() {
    let patch = |chno: u32| ItemPatchDto {
        input: Some("src".to_string()),
        kind: OverrideItemKind::Live,
        id: "1".to_string(),
        patch: ItemOverridePatch { chno: Some(OverrideFieldOp::Set(chno)), ..Default::default() },
        hint: None,
    };
    let first_restore = vec![patch(3)];

    // Fresh reads the intended value: either the lost first write
    // landed or another editor saved the same value (a conflict).
    // Neither restore point is safe, so the retry offers no Undo.
    assert_eq!(
        retry_restore_patches(&first_restore, &[patch(5)], &[patch(5)]),
        None,
        "an intended-value capture cannot prove the first write committed"
    );

    // No commit yet: fresh still reads the restore value.
    let merged = retry_restore_patches(&first_restore, &[patch(3)], &[patch(5)]).expect("unambiguous");
    assert_eq!(merged[0].patch.chno, Some(OverrideFieldOp::Set(3)));

    // Another editor changed the number in between: Undo must
    // restore the value the retry displaced, not the first one.
    let merged = retry_restore_patches(&first_restore, &[patch(99)], &[patch(5)]).expect("unambiguous");
    assert_eq!(merged[0].patch.chno, Some(OverrideFieldOp::Set(99)), "the intervening edit is the restore point");

    // A proposal selected only for the retry has no first-capture
    // entry: its fresh restore patch is covered as-is.
    let patch_for = |id: &str, chno: u32| ItemPatchDto {
        input: Some("src".to_string()),
        kind: OverrideItemKind::Live,
        id: id.to_string(),
        patch: ItemOverridePatch { chno: Some(OverrideFieldOp::Set(chno)), ..Default::default() },
        hint: None,
    };
    let merged = retry_restore_patches(&first_restore, &[patch(3), patch_for("2", 8)], &[patch(5), patch_for("2", 8)])
        .expect("unambiguous");
    assert_eq!(merged.len(), 2, "every patch being saved lands in the retry Undo snapshot");
    assert_eq!(merged[1].id, "2");
    assert_eq!(merged[1].patch.chno, Some(OverrideFieldOp::Set(8)));

    // An item completed by the first attempt keeps its restore
    // entry even though the retry does not save it again.
    let merged = retry_restore_patches(&[patch(3), patch_for("2", 7)], &[patch(3)], &[patch(5)]).expect("unambiguous");
    assert_eq!(merged.len(), 2);
    assert_eq!(merged[0].patch.chno, Some(OverrideFieldOp::Set(3)));
    assert_eq!(merged[1].id, "2");
    assert_eq!(merged[1].patch.chno, Some(OverrideFieldOp::Set(7)));
}

#[test]
fn input_scope_save_groups_alias_and_parent_into_one_request() {
    let classes: HashMap<String, Vec<String>> = HashMap::from([
        ("parent".to_string(), vec!["parent".to_string(), "alias".to_string()]),
        ("alias".to_string(), vec!["parent".to_string(), "alias".to_string()]),
    ]);
    let patch_for = |input: &str, id: &str| ItemPatchDto {
        input: Some(input.to_string()),
        kind: OverrideItemKind::Live,
        id: id.to_string(),
        patch: ItemOverridePatch { group: Some(OverrideFieldOp::Set("G".to_string())), ..Default::default() },
        hint: None,
    };
    let patches = vec![patch_for("parent", "1"), patch_for("alias", "2")];
    let requests = Rc::new(std::cell::RefCell::new(Vec::<(String, usize)>::new()));
    let outcome = futures::executor::block_on(save_patch_sets_with(
        OverrideScopeDto::Input,
        None,
        patches.clone(),
        None,
        &HashMap::new(),
        false,
        &classes,
        |_scope, name| async move {
            assert_eq!(name, "parent", "the file is fetched once under the parent name");
            Ok(Some(OverrideFileDto { revision: "rev-1".to_string(), ..Default::default() }))
        },
        {
            let requests = Rc::clone(&requests);
            move |request: OverrideSaveRequest| {
                let requests = Rc::clone(&requests);
                async move {
                    requests.borrow_mut().push((request.name.clone(), request.patches.len()));
                    Ok("rev-2".to_string())
                }
            }
        },
    ));
    assert_eq!(*requests.borrow(), vec![("parent".to_string(), 2)], "one request per resolved file");
    assert!(outcome.succeeded_inputs.contains("parent"));
    assert!(outcome.succeeded_inputs.contains("alias"), "the alias runtime name counts as saved");
    assert_eq!(outcome.remaining_patches(OverrideScopeDto::Input, &patches), Vec::<ItemPatchDto>::new());
    assert_eq!(outcome.saved_revisions.get("parent"), Some(&"rev-2".to_string()));
}

#[test]
fn epg_proposal_batches_combine_in_request_order_by_identity() {
    let request = |id: &str| shared::model::EpgProposalRequestItemDto {
        input: "src".to_string(),
        kind: OverrideItemKind::Live,
        id: id.to_string(),
        name: format!("name-{id}"),
    };
    let proposal = |id: &str, channel: &str| EpgProposalDto {
        input: "src".to_string(),
        kind: OverrideItemKind::Live,
        id: id.to_string(),
        name: format!("name-{id}"),
        epg_channel_id: Some(channel.to_string()),
        score: Some(90),
        exact: true,
        threshold: 80,
    };
    // Batch two answers out of order and truncates the guide.
    let batches = vec![
        EpgProposalsResponseDto { threshold: 80, proposals: vec![proposal("1", "ch-1")], guide_truncated: false },
        EpgProposalsResponseDto {
            threshold: 80,
            proposals: vec![proposal("3", "ch-3"), proposal("2", "ch-2")],
            guide_truncated: true,
        },
    ];

    let combined = combine_epg_proposal_batches(&[request("1"), request("2"), request("3")], batches);
    assert!(combined.guide_truncated, "the truncation warning survives across batches");
    assert_eq!(combined.threshold, 80);
    assert_eq!(
        combined.proposals.iter().map(|proposal| proposal.epg_channel_id.as_deref()).collect::<Vec<_>>(),
        vec![Some("ch-1"), Some("ch-2"), Some("ch-3")],
        "proposals land in request order regardless of batch order"
    );
    assert_eq!(epg_preselected(&combined.proposals, false), vec![true, true, true]);
}

#[test]
fn truncated_guide_preselects_nothing() {
    let proposals = vec![EpgProposalDto {
        input: "src".to_string(),
        kind: OverrideItemKind::Live,
        id: "1".to_string(),
        name: "name-1".to_string(),
        epg_channel_id: Some("guide-1".to_string()),
        score: Some(90),
        exact: false,
        threshold: 0,
    }];
    assert_eq!(epg_preselected(&proposals, true), vec![false]);
    assert_eq!(epg_preselected(&proposals, false), vec![true]);
}

#[test]
fn hidden_overlay_under_parent_clears_alias_scoped_keys() {
    let entry = |input: &str, hidden: serde_json::Value| OverrideEntryDto {
        input: Some(input.to_string()),
        kind: OverrideItemKind::Live,
        id: "a".to_string(),
        hint: None,
        fields: BTreeMap::from([("hidden".to_string(), hidden)]),
    };
    let classes = HashMap::from([
        ("parent-src".to_string(), vec!["parent-src".to_string(), "alias-src".to_string()]),
        ("alias-src".to_string(), vec!["parent-src".to_string(), "alias-src".to_string()]),
    ]);
    // Input layer fetched under the runtime (alias) name.
    let mut keys = hidden_item_keys(&[entry("alias-src", serde_json::Value::Bool(true))], "alias-src", &classes);
    assert!(keys.contains(&("parent-src".to_string(), OverrideItemKind::Live, "a".to_string())));
    // Target layer scoped to the parent clears every member key.
    apply_hidden_overlay(&mut keys, &[entry("parent-src", serde_json::Value::Bool(false))], "parent-src", &classes);
    assert!(keys.is_empty(), "parent-scoped clear must remove the alias-scoped key: {keys:?}");
}

#[test]
fn empty_alias_entry_never_shadows_the_parent_entry() {
    let classes = HashMap::from([
        ("parent-src".to_string(), vec!["parent-src".to_string(), "alias-src".to_string()]),
        ("alias-src".to_string(), vec!["parent-src".to_string(), "alias-src".to_string()]),
    ]);
    // File order: parent entry first, empty alias entry last. The
    // server prunes empty entries before the later section wins, so
    // the parent entry stays effective in every selection.
    let parent_fields = BTreeMap::from([
        ("hidden".to_string(), serde_json::Value::Bool(true)),
        ("name".to_string(), serde_json::Value::String("Parent".to_string())),
    ]);
    let entries = vec![
        OverrideEntryDto {
            input: Some("parent-src".to_string()),
            kind: OverrideItemKind::Live,
            id: "42".to_string(),
            hint: None,
            fields: parent_fields.clone(),
        },
        OverrideEntryDto {
            input: Some("alias-src".to_string()),
            kind: OverrideItemKind::Live,
            id: "42".to_string(),
            hint: Some("group / title".to_string()),
            fields: BTreeMap::new(),
        },
    ];
    let parent_key = ("parent-src".to_string(), OverrideItemKind::Live, "42".to_string());
    let map = entry_fields_map(&entries, "target", &classes);
    assert_eq!(map.len(), 1);
    assert_eq!(map.get(&parent_key), Some(&parent_fields));

    let wanted: HashSet<(String, &'static str, String)> =
        HashSet::from([("parent-src".to_string(), "live", "42".to_string())]);
    let mut out = HashMap::new();
    collect_wanted_entries(&entries, "target", &wanted, &classes, &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(out.get(&("parent-src".to_string(), "live", "42".to_string())), Some(&parent_fields));

    let mut keys = HashSet::new();
    apply_hidden_overlay(&mut keys, &entries, "target", &classes);
    assert_eq!(
        keys,
        HashSet::from([
            ("parent-src".to_string(), OverrideItemKind::Live, "42".to_string()),
            ("alias-src".to_string(), OverrideItemKind::Live, "42".to_string()),
        ])
    );
}

#[test]
fn provenance_matches_alias_item_under_parent_target_entry() {
    let mut aliased = (*live(1, "42", "Alpha")).clone();
    aliased.input_name = Arc::from("alias-src");
    let item = Rc::new(aliased);
    let classes = HashMap::from([
        ("parent-src".to_string(), vec!["parent-src".to_string(), "alias-src".to_string()]),
        ("alias-src".to_string(), vec!["parent-src".to_string(), "alias-src".to_string()]),
    ]);
    let target_entries = entry_fields_map(
        &[OverrideEntryDto {
            input: Some("parent-src".to_string()),
            kind: OverrideItemKind::Live,
            id: "42".to_string(),
            hint: None,
            fields: BTreeMap::from([("name".to_string(), serde_json::Value::String("TargetName".to_string()))]),
        }],
        "target",
        &classes,
    );
    let prov = provenance_from_override_files(OverrideScopeDto::Input, Some(&target_entries), None, &item, &classes);
    let prov = prov.expect("target entry stored under the parent input must match the alias item");
    assert_eq!(
        prov.target_override.and_then(|fields| fields.get("name").cloned()),
        Some(serde_json::Value::String("TargetName".to_string()))
    );
}

#[test]
fn undo_stored_fields_find_parent_entry_for_alias_patch() {
    let classes = HashMap::from([
        ("parent-src".to_string(), vec!["parent-src".to_string(), "alias-src".to_string()]),
        ("alias-src".to_string(), vec!["parent-src".to_string(), "alias-src".to_string()]),
    ]);
    let entries: HashMap<(String, &'static str, String), BTreeMap<String, serde_json::Value>> = HashMap::from([(
        ("parent-src".to_string(), "live", "42".to_string()),
        BTreeMap::from([("name".to_string(), serde_json::Value::String("StoredName".to_string()))]),
    )]);
    let patch = ItemPatchDto {
        input: Some("alias-src".to_string()),
        kind: OverrideItemKind::Live,
        id: "42".to_string(),
        patch: ItemOverridePatch { name: Some(OverrideFieldOp::Set("NewName".to_string())), ..Default::default() },
        hint: None,
    };
    let fields =
        undo_stored_fields(&entries, &patch, &classes).expect("parent entry must be found for the alias patch");
    let restore = previous_patch_from_entry(fields, &patch.patch);
    assert_eq!(restore.name, Some(OverrideFieldOp::Set("StoredName".to_string())));
}

#[test]
fn undo_capture_restores_the_winning_later_entry_not_the_parent_entry() {
    let classes = HashMap::from([
        ("parent-src".to_string(), vec!["parent-src".to_string(), "alias-src".to_string()]),
        ("alias-src".to_string(), vec!["parent-src".to_string(), "alias-src".to_string()]),
    ]);
    // File order: the alias section is stored after the parent
    // section, so its entry is the effective one a rewrite changes.
    let file_entries = vec![
        OverrideEntryDto {
            input: Some("parent-src".to_string()),
            kind: OverrideItemKind::Live,
            id: "42".to_string(),
            hint: None,
            fields: BTreeMap::from([("name".to_string(), serde_json::Value::String("Parent".to_string()))]),
        },
        OverrideEntryDto {
            input: Some("alias-src".to_string()),
            kind: OverrideItemKind::Live,
            id: "42".to_string(),
            hint: None,
            fields: BTreeMap::from([("name".to_string(), serde_json::Value::String("Alias".to_string()))]),
        },
    ];
    let wanted: HashSet<(String, &'static str, String)> =
        HashSet::from([("parent-src".to_string(), "live", "42".to_string())]);
    let mut entries: HashMap<(String, &'static str, String), BTreeMap<String, serde_json::Value>> = HashMap::new();
    collect_wanted_entries(&file_entries, "parent-src", &wanted, &classes, &mut entries);
    let patch = ItemPatchDto {
        input: Some("parent-src".to_string()),
        kind: OverrideItemKind::Live,
        id: "42".to_string(),
        patch: ItemOverridePatch { name: Some(OverrideFieldOp::Set("New Alias".to_string())), ..Default::default() },
        hint: None,
    };
    let fields = undo_stored_fields(&entries, &patch, &classes).expect("the winning entry must be found");
    let restore = previous_patch_from_entry(fields, &patch.patch);
    assert_eq!(
        restore.name,
        Some(OverrideFieldOp::Set("Alias".to_string())),
        "undo must restore the effective alias value the rewrite replaced"
    );
}

#[test]
fn filter_wanted_entries_keeps_only_wanted_identities() {
    let entry = |input: &str, id: &str| OverrideEntryDto {
        input: Some(input.to_string()),
        kind: OverrideItemKind::Live,
        id: id.to_string(),
        hint: None,
        fields: BTreeMap::from([("name".to_string(), serde_json::Value::String(format!("{input}/{id}")))]),
    };
    let entries = vec![entry("parent-src", "1"), entry("parent-src", "2"), entry("other-src", "1")];
    let wanted: HashSet<(String, &'static str, String)> =
        HashSet::from([("parent-src".to_string(), "live", "1".to_string())]);
    let kept = filter_wanted_entries(&entries, "alias-src", &wanted, &HashMap::new());
    assert_eq!(kept.len(), 1, "only the wanted parent entry is kept: {kept:?}");
    assert_eq!(kept[0].id, "1");
    assert_eq!(kept[0].input.as_deref(), Some("parent-src"));
}

#[test]
fn error_for_patches_resolves_alias_input_to_parent_file() {
    let classes = HashMap::from([
        ("parent-src".to_string(), vec!["parent-src".to_string(), "alias-src".to_string()]),
        ("alias-src".to_string(), vec!["parent-src".to_string(), "alias-src".to_string()]),
    ]);
    // Keyed by the parent file only: a raw alias lookup would miss it.
    let outcome = SavePatchSetsOutcome {
        succeeded_inputs: HashSet::new(),
        target_saved: false,
        saved_revisions: HashMap::new(),
        errors_by_file: BTreeMap::from([("parent-src".to_string(), "parent save failed".to_string())]),
    };
    let alias_patch = ItemPatchDto {
        input: Some("alias-src".to_string()),
        kind: OverrideItemKind::Live,
        id: "42".to_string(),
        patch: ItemOverridePatch { name: Some(OverrideFieldOp::Set("NewName".to_string())), ..Default::default() },
        hint: None,
    };
    assert_eq!(
        outcome
            .error_for_patches(OverrideScopeDto::Input, None, &classes, std::slice::from_ref(&alias_patch))
            .as_deref(),
        Some("parent save failed")
    );
    let other_patch = ItemPatchDto {
        input: Some("other-src".to_string()),
        kind: OverrideItemKind::Live,
        id: "42".to_string(),
        patch: ItemOverridePatch { name: Some(OverrideFieldOp::Set("NewName".to_string())), ..Default::default() },
        hint: None,
    };
    assert_eq!(
        outcome.error_for_patches(OverrideScopeDto::Input, None, &classes, std::slice::from_ref(&other_patch)),
        None
    );
}

#[test]
fn error_for_patches_uses_target_name_in_target_scope() {
    let classes = HashMap::from([
        ("parent-src".to_string(), vec!["parent-src".to_string(), "alias-src".to_string()]),
        ("alias-src".to_string(), vec!["parent-src".to_string(), "alias-src".to_string()]),
    ]);
    // The patch input resolves to parent-src, so only target_name
    // resolution returns the target error.
    let outcome = SavePatchSetsOutcome {
        succeeded_inputs: HashSet::new(),
        target_saved: false,
        saved_revisions: HashMap::new(),
        errors_by_file: BTreeMap::from([
            ("my-target".to_string(), "target save failed".to_string()),
            ("parent-src".to_string(), "parent save failed".to_string()),
        ]),
    };
    let patch = ItemPatchDto {
        input: Some("parent-src".to_string()),
        kind: OverrideItemKind::Live,
        id: "42".to_string(),
        patch: ItemOverridePatch { name: Some(OverrideFieldOp::Set("NewName".to_string())), ..Default::default() },
        hint: None,
    };
    assert_eq!(
        outcome
            .error_for_patches(OverrideScopeDto::Target, Some("my-target"), &classes, std::slice::from_ref(&patch))
            .as_deref(),
        Some("target save failed")
    );
    assert_eq!(
        outcome.error_for_patches(
            OverrideScopeDto::Target,
            Some("missing-target"),
            &classes,
            std::slice::from_ref(&patch)
        ),
        None
    );
    assert_eq!(outcome.error_for_patches(OverrideScopeDto::Target, None, &classes, std::slice::from_ref(&patch)), None);
}
