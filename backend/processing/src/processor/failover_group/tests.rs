use super::*;
use shared::{
    model::{
        AutoGroupOverrideDto, ChannelMemberRefDto, EpgConflictMode, FailoverGroupPolicy, FailoverGroupingMode,
        FailoverGroupsConfig, FailoverOverrideDiagnosticsDto, InactiveManualGroupDto, LiveStreamProperties,
        ManualFailoverGroupDto, MemberSelectorDto, PlaylistGroup, PlaylistItem, PlaylistItemHeader, PlaylistItemType,
        SelectorReportDto, SelectorStatus, StreamProperties, TargetFailoverOverridesDto, UnresolvedRefDto,
        XtreamCluster,
    },
    utils::Internable,
};
use tuliprox_repository::{FailoverGroupOrigin, PendingFailoverGroup};

fn live(input: &str, stream_id: &str, title: &str) -> PlaylistItem {
    let mut header = PlaylistItemHeader {
        input_name: input.intern(),
        id: stream_id.intern(),
        title: title.intern(),
        name: title.intern(),
        url: format!("http://{input}.invalid/live/u/p/{stream_id}.ts").intern(),
        item_type: PlaylistItemType::Live,
        xtream_cluster: XtreamCluster::Live,
        ..Default::default()
    };
    header.freeze_input_stream_id();
    header.gen_uuid();
    PlaylistItem { header }
}

fn group(title: &str, channels: Vec<PlaylistItem>) -> PlaylistGroup {
    PlaylistGroup { id: 1, title: title.intern(), channels, xtream_cluster: XtreamCluster::Live }
}

fn cfg() -> FailoverGroupsConfig { FailoverGroupsConfig::default() }

fn with_epg(mut item: PlaylistItem, epg: &str) -> PlaylistItem {
    item.header.epg_channel_id = Some(epg.intern());
    item
}

fn overrides_with_manual(id: &str, members: &[(&str, &str)]) -> TargetFailoverOverridesDto {
    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.groups.push(ManualFailoverGroupDto {
        id: id.into(),
        name: id.into(),
        members: members
            .iter()
            .map(|(input, stream_id)| {
                ChannelMemberRefDto { input: (*input).into(), stream_id: (*stream_id).into() }.into()
            })
            .collect(),
        ..Default::default()
    });
    overrides
}

fn set_archive(item: &mut PlaylistItem, duration: i32) {
    let props = LiveStreamProperties { tv_archive: Some(1), tv_archive_duration: Some(duration), ..Default::default() };
    item.header.additional_properties = Some(StreamProperties::Live(Box::new(props)));
}

fn archive_of(item: &PlaylistItem) -> Option<i32> {
    match &item.header.additional_properties {
        Some(StreamProperties::Live(live)) => live.tv_archive_duration,
        _ => None,
    }
}

#[test]
fn auto_groups_same_caption_across_inputs() {
    let mut playlist = vec![group(
        "News",
        vec![live("solis", "1", "ZDF HD"), live("korath", "7", "ZDF FHD"), live("solis", "2", "ARD")],
    )];
    let pending = group_playlist(&cfg(), None, "T", &mut playlist).groups;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].members.len(), 2);
    assert_eq!(pending[0].origin, FailoverGroupOrigin::Auto);
    let titles: Vec<_> = playlist[0].channels.iter().map(|c| c.header.title.to_string()).collect();
    assert_eq!(titles, vec!["ZDF HD", "ARD"]); // group item at representative position
    assert_eq!(playlist[0].channels[0].header.uuid, pending[0].group_uuid);
}

#[test]
fn single_member_key_is_not_grouped() {
    let mut playlist = vec![group("News", vec![live("solis", "1", "ZDF HD"), live("solis", "2", "ARD")])];
    assert!(group_playlist(&cfg(), None, "T", &mut playlist).groups.is_empty());
    assert_eq!(playlist[0].channels.len(), 2);
}

#[test]
fn dsl_opt_out_and_forced_key() {
    let mut a = live("solis", "1", "ZDF HD");
    a.header.failover_group = Some("".intern());
    let mut b = live("korath", "7", "Zweites");
    b.header.failover_group = Some("zdf hd".intern());
    let c = live("veyra", "3", "ZDF");
    let mut playlist = vec![group("News", vec![a, b, c])];
    let pending = group_playlist(&cfg(), None, "T", &mut playlist).groups;
    assert_eq!(pending.len(), 1);
    let inputs: Vec<_> = pending[0].members.iter().map(|m| m.header.input_name.to_string()).collect();
    assert_eq!(inputs, vec!["korath", "veyra"]);
}

/// A managed channel: host-assigned `plugin:` + 64 lowercase hex id, failover key owned by the plugin.
fn managed(input: &str, stream_id: &str, title: &str, key: &str) -> PlaylistItem {
    let mut item = live(input, stream_id, title);
    item.header.id = format!("plugin:{stream_id:0>64}").intern();
    item.header.failover_group = Some(key.intern());
    item
}

#[test]
fn managed_failover_keys_are_opaque() {
    // Quality words are not stripped from a plugin key: these are two groups of one member each.
    let mut playlist = vec![group(
        "Sports",
        vec![managed("solis", "1", "Arsenal HD", "Arsenal HD"), managed("solis", "2", "Arsenal", "Arsenal")],
    )];
    assert!(group_playlist(&cfg(), None, "T", &mut playlist).groups.is_empty());

    // Case folding still applies, so the two spellings land in one group.
    let mut playlist =
        vec![group("Sports", vec![managed("solis", "1", "First", "HD"), managed("solis", "2", "Second", "hd")])];
    let pending = group_playlist(&cfg(), None, "T", &mut playlist).groups;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].members.len(), 2);
}

#[test]
fn provider_item_with_plugin_prefixed_id_keeps_dsl_normalization() {
    // Only the host-minted shape (`plugin:` + 64 lowercase hex) is a managed channel. A provider
    // item that merely starts with the prefix uses the normal DSL forced-key normalization, which
    // strips the quality token and groups both channels.
    let mut a = live("solis", "1", "Arsenal HD");
    a.header.id = "plugin:123".intern();
    a.header.failover_group = Some("Arsenal HD".intern());
    let mut b = live("korath", "2", "Arsenal");
    b.header.id = "plugin:123".intern();
    b.header.failover_group = Some("Arsenal".intern());
    let mut playlist = vec![group("Sports", vec![a, b])];

    let pending = group_playlist(&cfg(), None, "T", &mut playlist).groups;

    assert_eq!(pending.len(), 1, "the DSL normalizer strips the quality token for a provider id");
    assert_eq!(pending[0].members.len(), 2);
}

#[test]
fn manual_group_wins_over_auto_and_keeps_order() {
    let overrides = overrides_with_manual("zdf", &[("korath", "7"), ("solis", "1")]);
    let mut playlist = vec![group(
        "News",
        vec![live("solis", "1", "ZDF HD"), live("korath", "7", "ZDF FHD"), live("veyra", "3", "ZDF")],
    )];
    let pending = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist).groups;
    let manual = pending.iter().find(|p| p.origin == FailoverGroupOrigin::Manual).expect("manual");
    let inputs: Vec<_> = manual.members.iter().map(|m| m.header.input_name.to_string()).collect();
    assert_eq!(inputs, vec!["korath", "solis"]);
    // veyra alone is a single member and stays a normal channel
    assert!(playlist[0].channels.iter().any(|c| c.header.input_name.as_ref() == "veyra"));
}

#[test]
fn excluded_member_never_grouped() {
    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.excluded.push(ChannelMemberRefDto { input: "solis".into(), stream_id: "1".into() });
    let mut playlist = vec![group("News", vec![live("solis", "1", "ZDF HD"), live("korath", "7", "ZDF FHD")])];
    assert!(group_playlist(&cfg(), Some(&overrides), "T", &mut playlist).groups.is_empty());
}

#[test]
fn auto_override_orders_and_marks_edited() {
    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.auto_overrides.push(AutoGroupOverrideDto {
        auto_key: "zdf".into(),
        order: vec![ChannelMemberRefDto { input: "korath".into(), stream_id: "7".into() }.into()],
        ..Default::default()
    });
    let mut playlist = vec![group("News", vec![live("solis", "1", "ZDF HD"), live("korath", "7", "ZDF FHD")])];
    let pending = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist).groups;
    assert_eq!(pending[0].origin, FailoverGroupOrigin::AutoEdited);
    assert_eq!(pending[0].members[0].header.input_name.as_ref(), "korath");
    assert_eq!(playlist[0].channels[0].header.title.as_ref(), "ZDF FHD"); // representative
}

#[test]
fn orphaned_manual_member_is_skipped() {
    let overrides = overrides_with_manual("zdf", &[("solis", "1"), ("korath", "7"), ("gone", "99")]);
    let mut playlist = vec![group("News", vec![live("solis", "1", "ZDF HD"), live("korath", "7", "ZDF FHD")])];
    let pending = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist).groups;
    assert_eq!(pending[0].members.len(), 2);
    assert_eq!(pending[0].orphaned, vec![ChannelMemberRefDto { input: "gone".into(), stream_id: "99".into() }]);
}

#[test]
fn manual_group_with_one_member_dissolves() {
    let overrides = overrides_with_manual("zdf", &[("solis", "1"), ("gone", "99")]);
    let mut playlist = vec![group("News", vec![live("solis", "1", "ZDF HD"), live("veyra", "2", "ARD")])];
    assert!(group_playlist(&cfg(), Some(&overrides), "T", &mut playlist).groups.is_empty());
    assert_eq!(playlist[0].channels.len(), 2);
}

#[test]
fn archive_is_max_of_members() {
    let mut a = live("solis", "1", "ZDF HD");
    set_archive(&mut a, 3);
    let mut b = live("korath", "7", "ZDF FHD");
    set_archive(&mut b, 7);
    let mut playlist = vec![group("News", vec![a, b])];
    group_playlist(&cfg(), None, "T", &mut playlist);
    assert_eq!(archive_of(&playlist[0].channels[0]), Some(7));
}

#[test]
fn group_archive_from_member_clears_representative_switch_off() {
    let mut a = live("solis", "1", "ZDF HD");
    a.header.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
        tv_archive: Some(0),
        tv_archive_duration: Some(0),
        catchup_disabled: true,
        ..LiveStreamProperties::default()
    })));
    let mut b = live("korath", "7", "ZDF FHD");
    set_archive(&mut b, 7);
    let mut playlist = vec![group("News", vec![a, b])];
    group_playlist(&cfg(), None, "T", &mut playlist);
    assert_eq!(archive_of(&playlist[0].channels[0]), Some(7));
    let Some(StreamProperties::Live(live_props)) = playlist[0].channels[0].header.additional_properties.as_ref() else {
        panic!("expected live properties");
    };
    assert!(!live_props.catchup_disabled);
    assert_eq!(live_props.tv_archive, Some(1));
}

#[test]
fn assemble_group_gets_tv_archive_and_catchup_of_first_archive_member_even_when_representative_has_none() {
    let a = live("solis", "1", "ZDF HD"); // representative has no archive or catchup
    let mut b = live("korath", "7", "ZDF FHD");
    let catchup = shared::model::CatchupProperties {
        mode: Some("default".intern()),
        days: Some("7".intern()),
        source: Some("?utc=${start}".intern()),
        ..Default::default()
    };
    b.header.time_shift = "7".intern();
    b.header.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
        tv_archive: Some(1),
        tv_archive_duration: Some(7),
        catchup: Some(catchup.clone()),
        ..Default::default()
    })));

    let mut playlist = vec![group("News", vec![a, b])];
    group_playlist(&cfg(), None, "T", &mut playlist);

    let group_channel = &playlist[0].channels[0];
    let StreamProperties::Live(live_props) = group_channel.header.additional_properties.as_ref().expect("live props")
    else {
        panic!("expected live properties");
    };
    assert_eq!(live_props.tv_archive, Some(1));
    assert_eq!(live_props.tv_archive_duration, Some(7));
    assert_eq!(live_props.catchup.as_ref(), Some(&catchup));
    assert_eq!(group_channel.header.time_shift.as_ref(), "7");
}

#[test]
fn vod_and_series_are_never_grouped() {
    let mut a = live("solis", "1", "Film");
    a.header.item_type = PlaylistItemType::Video;
    a.header.xtream_cluster = XtreamCluster::Video;
    let mut b = live("korath", "2", "Film");
    b.header.item_type = PlaylistItemType::Video;
    b.header.xtream_cluster = XtreamCluster::Video;
    let mut playlist = vec![PlaylistGroup {
        id: 1,
        title: "Movies".intern(),
        channels: vec![a, b],
        xtream_cluster: XtreamCluster::Video,
    }];
    assert!(group_playlist(&cfg(), None, "T", &mut playlist).groups.is_empty());
}

#[test]
fn different_epg_ids_split_the_auto_bucket() {
    let mut playlist = vec![group(
        "Sport",
        vec![
            with_epg(live("solis", "1", "Sport 1 HD"), "sport1.de"),
            with_epg(live("korath", "7", "Sport 1"), "sport1.de"),
            with_epg(live("veyra", "3", "Sport 1 FHD"), "sport1.uk"),
            with_epg(live("orun", "4", "Sport 1"), "sport1.uk"),
            live("solis", "9", "Sport 1"), // no EPG id → stays a normal channel
        ],
    )];
    let pending = group_playlist(&cfg(), None, "T", &mut playlist).groups;
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().all(|p| p.epg_split && p.members.len() == 2));
    assert!(playlist[0]
        .channels
        .iter()
        .any(|c| c.header.input_name.as_ref() == "solis" && c.header.id.as_ref() == "9"));
}

#[test]
fn epg_conflict_ignore_keeps_one_group() {
    let mut config = cfg();
    config.epg_conflict = EpgConflictMode::Ignore;
    let mut playlist = vec![group(
        "Sport",
        vec![
            with_epg(live("solis", "1", "Sport 1"), "sport1.de"),
            with_epg(live("korath", "7", "Sport 1"), "sport1.uk"),
        ],
    )];
    let pending = group_playlist(&config, None, "T", &mut playlist).groups;
    assert_eq!((pending.len(), pending[0].epg_split), (1, false));
}

#[test]
fn dsl_forced_key_is_never_split() {
    let mut a = with_epg(live("solis", "1", "Eins"), "a.de");
    a.header.failover_group = Some("eins".intern());
    let mut b = with_epg(live("korath", "7", "One"), "b.uk");
    b.header.failover_group = Some("eins".intern());
    let mut playlist = vec![group("News", vec![a, b])];
    let pending = group_playlist(&cfg(), None, "T", &mut playlist).groups;
    assert_eq!((pending.len(), pending[0].members.len()), (1, 2));
}

#[test]
fn match_normalize_groups_prefixed_and_unprefixed_captions() {
    let mut config = cfg();
    config.match_normalize.strip_regex = Some(r"^\s*(?:\|[A-Z]{2,3}\||[A-Z]{2,3}\s*[:|])\s*".to_string());
    config.match_normalize.ignore_tokens = vec!["hevc".to_string()];
    config.prepare().expect("valid");
    let mut playlist = vec![group("News", vec![live("solis", "1", "DE: ZDF HEVC"), live("korath", "7", "ZDF")])];
    let pending = group_playlist(&config, None, "T", &mut playlist).groups;
    assert_eq!((pending.len(), pending[0].members.len()), (1, 2));
}

#[test]
fn name_strip_quality_cleans_derived_name_only() {
    assert_eq!(strip_quality_words("ZDF [FHD]"), "ZDF");
    assert_eq!(strip_quality_words("DE: ZDF HD"), "DE: ZDF");
    assert_eq!(strip_quality_words("ZDF-HD"), "ZDF-HD");
    assert_eq!(strip_quality_words("HD"), "HD"); // nothing left → original
    let mut config = cfg();
    config.name_strip_quality = true;
    let mut playlist = vec![group("News", vec![live("solis", "1", "ZDF HD"), live("korath", "7", "ZDF FHD")])];
    group_playlist(&config, None, "T", &mut playlist);
    assert_eq!(playlist[0].channels[0].header.title.as_ref(), "ZDF");
}

#[test]
fn emptied_playlist_group_is_dropped_and_group_uuid_is_stable() {
    let build =
        || vec![group("A", vec![live("solis", "1", "ZDF HD")]), group("B", vec![live("korath", "7", "ZDF FHD")])];
    let mut first = build();
    let p1 = group_playlist(&cfg(), None, "T", &mut first).groups;
    let mut second = build();
    let p2 = group_playlist(&cfg(), None, "T", &mut second).groups;
    assert_eq!(first.len(), 1);
    assert_eq!(p1[0].group_uuid, p2[0].group_uuid);
}

#[test]
fn members_keep_original_uuid_and_group_item_is_marked() {
    let a = live("solis", "1", "ZDF HD");
    let b = live("korath", "7", "ZDF FHD");
    let (uuid_a, uuid_b) = (a.header.uuid, b.header.uuid);
    let mut playlist = vec![group("News", vec![a, b])];
    let pending = group_playlist(&cfg(), None, "T", &mut playlist).groups;
    assert_eq!(pending[0].members.iter().map(|m| m.header.uuid).collect::<Vec<_>>(), vec![uuid_a, uuid_b]);
    assert_eq!(playlist[0].channels[0].header.failover_group_uuid, Some(pending[0].group_uuid));
}

fn rf(input: &str, stream_id: &str) -> ChannelMemberRefDto {
    ChannelMemberRefDto { input: input.into(), stream_id: stream_id.into() }
}

fn auto_override(key: &str) -> AutoGroupOverrideDto {
    AutoGroupOverrideDto { auto_key: key.into(), ..Default::default() }
}

fn diagnostics_of(
    config: &FailoverGroupsConfig,
    overrides: Option<&TargetFailoverOverridesDto>,
    playlist: &[PlaylistGroup],
) -> FailoverOverrideDiagnosticsDto {
    collect_group_candidates(config, overrides, playlist).1
}

fn refs_of(group: &PendingFailoverGroup) -> Vec<(String, String)> {
    group.members.iter().map(|m| (m.header.input_name.to_string(), m.header.id.to_string())).collect()
}

fn pair(input: &str, stream_id: &str) -> (String, String) { (input.to_string(), stream_id.to_string()) }

fn find<'a>(pending: &'a [PendingFailoverGroup], origin: FailoverGroupOrigin, key: &str) -> &'a PendingFailoverGroup {
    pending.iter().find(|p| p.origin == origin && p.key.as_ref() == key).expect("group present")
}

#[test]
fn manual_id_equal_to_auto_key_yields_two_groups() {
    let overrides = overrides_with_manual("zdf", &[("veyra", "3"), ("orun", "4")]);
    let mut playlist = vec![group(
        "News",
        vec![
            live("solis", "1", "ZDF HD"),
            live("korath", "7", "ZDF FHD"),
            live("veyra", "3", "RTL"),
            live("orun", "4", "Sat"),
        ],
    )];
    let pending = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist).groups;
    assert_eq!(pending.len(), 2);
    let manual = find(&pending, FailoverGroupOrigin::Manual, "zdf");
    let auto = find(&pending, FailoverGroupOrigin::Auto, "zdf");
    assert_ne!(manual.group_uuid, auto.group_uuid);
    assert_eq!(manual.group_uuid, group_uuid("T", CandidateOrigin::Manual, "zdf"));
    assert_eq!(auto.group_uuid, group_uuid("T", CandidateOrigin::Auto, "zdf"));
    assert_eq!(group_uuid("T", CandidateOrigin::AutoEdited, "zdf"), auto.group_uuid);
}

#[test]
fn auto_add_is_exclusive_regardless_of_bucket_order() {
    let build_playlist = || {
        vec![group(
            "All",
            vec![
                live("p", "a1", "Alpha"),
                live("p", "a2", "Alpha"),
                live("p", "a3", "Alpha"),
                live("p", "b1", "Beta"),
                live("p", "b2", "Beta"),
                live("p", "b3", "Beta"),
                live("p", "z1", "Zulu"),
                live("p", "z2", "Zulu"),
            ],
        )]
    };
    let mut to_alpha = auto_override("alpha");
    to_alpha.add.push(rf("p", "b1"));
    let mut to_zulu = auto_override("zulu");
    to_zulu.add.push(rf("p", "a1"));

    for reversed in [false, true] {
        let mut overrides = TargetFailoverOverridesDto::new("T");
        if reversed {
            overrides.auto_overrides.extend([to_zulu.clone(), to_alpha.clone()]);
        } else {
            overrides.auto_overrides.extend([to_alpha.clone(), to_zulu.clone()]);
        }
        let mut playlist = build_playlist();
        let pending = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist).groups;
        assert_eq!(pending.len(), 3);

        let mut all: Vec<_> = pending.iter().flat_map(refs_of).collect();
        let total = all.len();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), total, "no channel may be in two groups");
        assert_eq!(total, 8, "no member lost");

        assert!(refs_of(find(&pending, FailoverGroupOrigin::AutoEdited, "alpha")).contains(&pair("p", "b1")));
        assert!(refs_of(find(&pending, FailoverGroupOrigin::AutoEdited, "zulu")).contains(&pair("p", "a1")));
        assert!(!refs_of(find(&pending, FailoverGroupOrigin::Auto, "beta")).contains(&pair("p", "b1")));
        assert!(!refs_of(find(&pending, FailoverGroupOrigin::AutoEdited, "alpha")).contains(&pair("p", "a1")));
    }
}

#[test]
fn too_small_override_group_releases_its_claims() {
    let mut to_alpha = auto_override("alpha");
    to_alpha.remove.push(rf("p", "a1"));
    to_alpha.add.push(rf("p", "b1"));
    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.auto_overrides.push(to_alpha);
    let mut playlist = vec![group(
        "All",
        vec![live("p", "a1", "Alpha"), live("p", "b1", "Beta"), live("p", "b2", "Beta"), live("p", "b3", "Beta")],
    )];
    let pending = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist).groups;
    assert_eq!(pending.len(), 1, "the one-member override group is not materialized");
    let beta = find(&pending, FailoverGroupOrigin::Auto, "beta");
    assert_eq!(refs_of(beta), vec![pair("p", "b1"), pair("p", "b2"), pair("p", "b3")]);
    assert!(playlist[0].channels.iter().any(|c| c.header.id.as_ref() == "a1"), "a1 stays a normal channel");
}

#[test]
fn stale_auto_override_is_reported() {
    let mut stale = auto_override("gone");
    stale.add.push(rf("solis", "2"));
    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.auto_overrides.push(stale);
    let mut playlist = vec![group(
        "News",
        vec![
            live("solis", "1", "ZDF HD"),
            live("korath", "7", "ZDF FHD"),
            live("solis", "2", "ARD"),
            live("veyra", "5", "ARD"),
        ],
    )];
    assert_eq!(diagnostics_of(&cfg(), Some(&overrides), &playlist).stale_auto_overrides, vec!["gone".to_string()]);
    let pending = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist).groups;
    // the stale add is not claimed: solis/2 stays in its natural bucket
    assert!(refs_of(find(&pending, FailoverGroupOrigin::Auto, "ard")).contains(&pair("solis", "2")));
}

#[test]
fn unresolved_refs_reported_for_auto_and_manual_groups() {
    let mut zdf = auto_override("zdf");
    zdf.order = vec![rf("gone", "9").into(), rf("korath", "7").into()];
    let mut overrides = overrides_with_manual("ard", &[("solis", "2"), ("veyra", "5"), ("gone", "99")]);
    overrides.auto_overrides.push(zdf);
    let mut playlist = vec![group(
        "News",
        vec![
            live("solis", "1", "ZDF HD"),
            live("korath", "7", "ZDF FHD"),
            live("solis", "2", "ARD"),
            live("veyra", "5", "ARD"),
        ],
    )];
    let diagnostics = diagnostics_of(&cfg(), Some(&overrides), &playlist);
    assert_eq!(diagnostics.unresolved_refs.len(), 2);
    assert!(diagnostics.unresolved_refs.iter().any(|u| u.group == "zdf" && u.member_ref == rf("gone", "9")));
    assert!(diagnostics.unresolved_refs.iter().any(|u| u.group == "ard" && u.member_ref == rf("gone", "99")));

    let pending = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist).groups;
    assert_eq!(find(&pending, FailoverGroupOrigin::AutoEdited, "zdf").orphaned, vec![rf("gone", "9")]);
    assert_eq!(find(&pending, FailoverGroupOrigin::Manual, "ard").orphaned, vec![rf("gone", "99")]);
}

#[test]
fn disabled_auto_group_is_dissolved_and_restorable() {
    let build_playlist = || {
        vec![group(
            "News",
            vec![live("solis", "1", "ZDF HD"), live("korath", "7", "ZDF FHD"), live("veyra", "3", "ARD")],
        )]
    };
    let mut disabled = auto_override("zdf");
    disabled.disabled = true;
    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.auto_overrides.push(disabled);

    let mut playlist = build_playlist();
    assert_eq!(diagnostics_of(&cfg(), Some(&overrides), &playlist).dissolved, vec!["zdf".to_string()]);
    assert!(group_playlist(&cfg(), Some(&overrides), "T", &mut playlist).groups.is_empty());
    assert_eq!(playlist[0].channels.len(), 3, "members stay ungrouped");

    overrides.auto_overrides.clear();
    let mut playlist = build_playlist();
    let pending = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist).groups;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].members.len(), 2);
}

#[test]
fn inactive_manual_group_is_reported() {
    let overrides = overrides_with_manual("m", &[("solis", "1"), ("gone", "99")]);
    let mut playlist = vec![group("News", vec![live("solis", "1", "ZDF HD"), live("korath", "7", "ZDF FHD")])];
    let diagnostics = diagnostics_of(&cfg(), Some(&overrides), &playlist);
    assert_eq!(diagnostics.inactive_manual_groups, vec![InactiveManualGroupDto { id: "m".into(), resolved: 1 }]);
    assert_eq!(diagnostics.unresolved_refs.len(), 1);
    // an inactive group does not hold its members: they regroup naturally
    let pending = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist).groups;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].origin, FailoverGroupOrigin::Auto);
    assert_eq!(pending[0].members.len(), 2);
}

#[test]
fn new_channel_joins_edited_auto_group_after_ordered_members() {
    let mut zdf = auto_override("zdf");
    zdf.order = vec![rf("korath", "7").into()];
    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.auto_overrides.push(zdf);
    let mut playlist = vec![group(
        "News",
        vec![live("solis", "1", "ZDF HD"), live("korath", "7", "ZDF FHD"), live("veyra", "3", "ZDF")],
    )];
    let pending = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist).groups;
    assert_eq!(refs_of(&pending[0]), vec![pair("korath", "7"), pair("solis", "1"), pair("veyra", "3")]);
}

#[test]
fn manual_beats_auto_add_and_reports_conflict() {
    let mut overrides = overrides_with_manual("m", &[("p", "a1"), ("p", "a2")]);
    let mut beta = auto_override("beta");
    beta.add.push(rf("p", "a1"));
    overrides.auto_overrides.push(beta);
    let mut playlist = vec![group(
        "All",
        vec![live("p", "a1", "Alpha"), live("p", "a2", "Alpha"), live("p", "b1", "Beta"), live("p", "b2", "Beta")],
    )];
    assert_eq!(diagnostics_of(&cfg(), Some(&overrides), &playlist).conflicting_refs, vec![rf("p", "a1")]);
    let pending = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist).groups;
    assert_eq!(refs_of(find(&pending, FailoverGroupOrigin::Manual, "m")), vec![pair("p", "a1"), pair("p", "a2")]);
    assert_eq!(
        refs_of(find(&pending, FailoverGroupOrigin::AutoEdited, "beta")),
        vec![pair("p", "b1"), pair("p", "b2")]
    );
}

#[test]
fn excluded_channel_usable_in_manual_group() {
    let mut overrides = overrides_with_manual("m", &[("solis", "1"), ("korath", "7")]);
    overrides.excluded.push(rf("solis", "1"));
    let mut playlist = vec![group("News", vec![live("solis", "1", "ZDF HD"), live("korath", "7", "ZDF FHD")])];
    let pending = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist).groups;
    assert_eq!(pending.len(), 1);
    assert_eq!(refs_of(&pending[0]), vec![pair("solis", "1"), pair("korath", "7")]);
}

#[test]
fn resolution_works_on_borrowed_catalog_entries() {
    let refs = [rf("p", "1"), rf("p", "2"), rf("p", "3")];
    let catalog: Vec<CatalogEntry<'_>> = refs
        .iter()
        .zip(["news", "news", "other"])
        .map(|(member_ref, key)| CatalogEntry {
            member_ref,
            natural_key: Some(key),
            dsl_forced: false,
            epg_channel_id: None,
            name: key,
            title: key,
            playlist_group: "News",
        })
        .collect();
    let resolution = resolve_failover_groups(&cfg(), None, &catalog);
    assert_eq!(resolution.candidates.len(), 1);
    assert_eq!(resolution.candidates[0].key, "news");
    assert_eq!(resolution.candidates[0].entries, vec![0, 1]);
    assert!(resolution.diagnostics.is_empty());
}

#[test]
fn catalog_lists_eligible_channels_in_playlist_order_with_natural_keys() {
    let mut forced = live("solis", "2", "ARD");
    forced.header.failover_group = Some("Das Erste".intern());
    let mut optout = live("solis", "3", "Local News");
    optout.header.failover_group = Some("".intern());
    let mut archived = with_epg(live("korath", "7", "ZDF FHD"), "zdf.de");
    set_archive(&mut archived, 3);
    archived.header.logo = "http://logo/zdf.png".intern();
    archived.header.group = "News".intern();
    let mut vod = live("solis", "9", "Movie");
    vod.header.xtream_cluster = XtreamCluster::Video;
    vod.header.item_type = PlaylistItemType::Video;
    let mut playlist = vec![group("News", vec![live("solis", "1", "ZDF HD"), forced, optout, archived, vod])];

    let batch = group_playlist(&cfg(), None, "T", &mut playlist);

    assert!(batch.enabled);
    let catalog = &batch.catalog;
    let titles: Vec<&str> = catalog.iter().map(|record| record.title.as_ref()).collect();
    assert_eq!(titles, ["ZDF HD", "ARD", "Local News", "ZDF FHD"], "playlist order, no VOD");
    let keys: Vec<(Option<&str>, bool)> =
        catalog.iter().map(|record| (record.natural_key.as_deref(), record.dsl_forced)).collect();
    assert!(keys[1].1, "dsl forced");
    assert_eq!(keys[2], (None, false), "opted out channel has no key");
    assert_eq!(keys[0].0, keys[3].0, "same natural key as the group built from both");
    assert!(keys[0].0.is_some());

    let zdf = &catalog[3];
    assert_eq!(zdf.member_ref, rf("korath", "7"));
    assert_eq!(zdf.provider_id, 7);
    assert!(zdf.has_archive);
    assert_eq!(zdf.epg_channel_id.as_deref(), Some("zdf.de"));
    assert_eq!(zdf.logo.as_ref(), "http://logo/zdf.png");
    assert_eq!(zdf.playlist_group.as_ref(), "News");
    assert!(!catalog[0].has_archive);
}

#[test]
fn catalog_keeps_header_name_next_to_display_title() {
    let mut item = live("solis", "1", "ZDF HD");
    item.header.name = "zdf_hd_raw".intern();
    item.header.title = "ZDF HD Display".intern();
    let mut playlist = vec![group("News", vec![item])];

    let batch = group_playlist(&cfg(), None, "T", &mut playlist);

    assert_eq!(batch.catalog[0].name.as_ref(), "zdf_hd_raw");
    assert_eq!(batch.catalog[0].title.as_ref(), "ZDF HD Display");
}

#[test]
fn catalog_is_complete_without_candidates_and_for_empty_playlist() {
    let mut playlist = vec![group("News", vec![live("solis", "1", "ZDF HD"), live("solis", "2", "ARD")])];
    let batch = group_playlist(&cfg(), None, "T", &mut playlist);
    assert!(batch.groups.is_empty());
    assert!(batch.enabled);
    assert_eq!(batch.catalog.len(), 2, "the catalog does not depend on groups being built");

    let mut empty = Vec::new();
    let batch = group_playlist(&cfg(), None, "T", &mut empty);
    assert!(batch.enabled && batch.groups.is_empty() && batch.catalog.is_empty());
}

#[test]
fn catalog_contains_channels_that_were_grouped_and_excluded() {
    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.excluded.push(rf("solis", "1"));
    let mut playlist = vec![group("News", vec![live("solis", "1", "ZDF HD"), live("korath", "7", "ZDF FHD")])];
    let batch = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist);
    assert!(batch.groups.is_empty());
    assert_eq!(batch.catalog.len(), 2, "excluded channels stay selectable in the editor");
}

fn resolved_candidate() -> ResolvedCandidate {
    ResolvedCandidate {
        key: "zdf".to_string(),
        origin: CandidateOrigin::Auto,
        policy: shared::model::FailoverGroupPolicy::Auto,
        entries: vec![0, 1],
        unresolved: Vec::new(),
        epg_split: false,
        name: None,
        logo: None,
        epg_channel_id: None,
        playlist_group: None,
    }
}

fn member<'a>(
    title: &'a str,
    logo: &'a str,
    epg_channel_id: Option<&'a str>,
    playlist_group: &'a str,
) -> MemberMetadata<'a> {
    MemberMetadata { name: title, title, logo, epg_channel_id, playlist_group }
}

#[test]
fn derive_group_metadata_falls_back_to_first_non_empty_member_values() {
    let members =
        [member("ZDF HD", "", Some("  "), "News"), member("ZDF", "http://logo/b.png", Some("zdf.de"), "Misc")];

    let derived = derive_group_metadata(&resolved_candidate(), members, true);

    assert_eq!((derived.name.as_str(), derived.title.as_str()), ("ZDF", "ZDF"));
    assert_eq!(derived.logo, "http://logo/b.png");
    assert_eq!(derived.epg_channel_id.as_deref(), Some("zdf.de"));
    assert_eq!(derived.playlist_group.as_deref(), Some("News"));
}

#[test]
fn derive_group_metadata_prefers_representative_and_overrides() {
    let members =
        [member("ZDF HD", "http://logo/a.png", Some("a.de"), ""), member("ZDF", "http://logo/b.png", None, "Misc")];

    let plain = derive_group_metadata(&resolved_candidate(), members, false);
    assert_eq!(plain.name, "ZDF HD");
    assert_eq!(plain.logo, "http://logo/a.png");
    assert_eq!(plain.epg_channel_id.as_deref(), Some("a.de"));
    assert_eq!(plain.playlist_group, None);

    let overridden = ResolvedCandidate {
        name: Some("Mine".to_string()),
        logo: Some("http://logo/own.png".to_string()),
        epg_channel_id: Some("own.de".to_string()),
        playlist_group: Some("Sport".to_string()),
        ..resolved_candidate()
    };
    let derived = derive_group_metadata(&overridden, members, true);
    assert_eq!((derived.name.as_str(), derived.title.as_str()), ("Mine", "Mine"));
    assert_eq!(derived.logo, "http://logo/own.png");
    assert_eq!(derived.epg_channel_id.as_deref(), Some("own.de"));
    assert_eq!(derived.playlist_group.as_deref(), Some("Sport"));
}

fn mapper_copy(item: &PlaylistItem, group: &str) -> PlaylistItem {
    let mut copy = item.clone();
    copy.header.group = group.intern();
    copy.header.uuid = shared::utils::create_alias_uuid(&item.header.uuid, group);
    copy
}

#[test]
fn auto_group_with_mapper_copy_in_another_group_becomes_group_copy() {
    let member_a = live("solis", "1", "ZDF HD");
    let copy_a = mapper_copy(&member_a, "Favourites");
    let member_b = live("korath", "7", "ZDF FHD");
    let mut playlist = vec![group("News", vec![member_a, member_b]), group("Favourites", vec![copy_a])];
    let batch = group_playlist(&cfg(), None, "T", &mut playlist);
    assert_eq!(batch.groups.len(), 1);
    let group = &batch.groups[0];
    assert_eq!(group.members.len(), 2, "members contain the stream once per input");
    let member_inputs: Vec<_> = group.members.iter().map(|m| m.header.input_name.as_ref()).collect();
    assert_eq!(member_inputs, vec!["solis", "korath"]);

    // Original position holds group channel
    assert_eq!(playlist[0].channels.len(), 1);
    let group_item = &playlist[0].channels[0];
    assert_eq!(group_item.header.uuid, group.group_uuid);
    assert_eq!(group_item.header.failover_group_uuid, Some(group.group_uuid));
    assert_eq!(group_item.header.group.as_ref(), "News");

    // Copy slot in Favourites holds group copy
    assert_eq!(playlist[1].channels.len(), 1);
    let copy_item = &playlist[1].channels[0];
    let expected_alias_uuid = shared::utils::create_alias_uuid(&group.group_uuid, "Favourites");
    assert_eq!(copy_item.header.uuid, expected_alias_uuid);
    assert_eq!(copy_item.header.failover_group_uuid, Some(group.group_uuid));
    assert_eq!(copy_item.header.group.as_ref(), "Favourites");
    assert_eq!(copy_item.header.title, group_item.header.title);
}

#[test]
fn manual_group_with_mapper_copy_in_another_group_becomes_group_copy() {
    let member_a = live("solis", "1", "ZDF HD");
    let copy_a = mapper_copy(&member_a, "Favourites");
    let member_b = live("korath", "7", "Zweites Deutsches Fernsehen");
    let mut playlist = vec![group("News", vec![member_a, member_b]), group("Favourites", vec![copy_a])];
    let overrides = overrides_with_manual("zdf-manual", &[("solis", "1"), ("korath", "7")]);
    let batch = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist);
    assert_eq!(batch.groups.len(), 1);
    let group = &batch.groups[0];
    assert_eq!(group.members.len(), 2, "members contain the stream once");

    // Original position holds group channel
    assert_eq!(playlist[0].channels.len(), 1);
    let group_item = &playlist[0].channels[0];
    assert_eq!(group_item.header.uuid, group.group_uuid);
    assert_eq!(group_item.header.failover_group_uuid, Some(group.group_uuid));
    assert_eq!(group_item.header.group.as_ref(), "News");

    // Copy slot in Favourites holds group copy
    assert_eq!(playlist[1].channels.len(), 1);
    let copy_item = &playlist[1].channels[0];
    let expected_alias_uuid = shared::utils::create_alias_uuid(&group.group_uuid, "Favourites");
    assert_eq!(copy_item.header.uuid, expected_alias_uuid);
    assert_eq!(copy_item.header.failover_group_uuid, Some(group.group_uuid));
    assert_eq!(copy_item.header.group.as_ref(), "Favourites");
}

#[test]
fn copy_in_same_playlist_group_as_group_channel_is_dropped() {
    let member_a = live("solis", "1", "ZDF HD");
    let copy_a = mapper_copy(&member_a, "News");
    let member_b = live("korath", "7", "ZDF FHD");
    let mut playlist = vec![group("News", vec![member_a, copy_a, member_b])];
    let batch = group_playlist(&cfg(), None, "T", &mut playlist);
    assert_eq!(batch.groups.len(), 1);
    let group = &batch.groups[0];
    assert_eq!(group.members.len(), 2);

    // Copy in the same group is dropped so News has only the group channel
    assert_eq!(playlist[0].channels.len(), 1);
    assert_eq!(playlist[0].channels[0].header.uuid, group.group_uuid);
}

#[test]
fn copy_of_ungrouped_channel_is_unchanged() {
    let single = live("solis", "1", "ZDF HD");
    let copy = mapper_copy(&single, "Favourites");
    let other = live("solis", "2", "ARD");
    let mut playlist = vec![group("News", vec![single, other]), group("Favourites", vec![copy])];
    let original_copy_uuid = playlist[1].channels[0].header.uuid;
    let batch = group_playlist(&cfg(), None, "T", &mut playlist);
    assert!(batch.groups.is_empty(), "no groups formed");

    assert_eq!(playlist[0].channels.len(), 2);
    assert_eq!(playlist[1].channels.len(), 1);
    let copy_after = &playlist[1].channels[0];
    assert_eq!(copy_after.header.uuid, original_copy_uuid);
    assert_eq!(copy_after.header.failover_group_uuid, None);
    assert_eq!(copy_after.header.group.as_ref(), "Favourites");
}

#[test]
fn catalog_records_contain_each_member_ref_once() {
    let member_a = live("solis", "1", "ZDF HD");
    let copy_a = mapper_copy(&member_a, "Favourites");
    let member_b = live("korath", "7", "ZDF FHD");
    let mut playlist = vec![group("News", vec![member_a, member_b]), group("Favourites", vec![copy_a])];
    let batch = group_playlist(&cfg(), None, "T", &mut playlist);
    let solis_records: Vec<_> =
        batch.catalog.iter().filter(|rec| rec.member_ref.input == "solis" && rec.member_ref.stream_id == "1").collect();
    assert_eq!(solis_records.len(), 1, "catalog contains each member ref once");
    assert_eq!(batch.catalog.len(), 2, "solis:1 and korath:7");
}

#[test]
fn multiple_copies_in_different_groups_each_become_group_copy() {
    let member_a = live("solis", "1", "ZDF HD");
    let copy_fav = mapper_copy(&member_a, "Favourites");
    let copy_kids = mapper_copy(&member_a, "Kids");
    let member_b = live("korath", "7", "ZDF FHD");
    let mut playlist = vec![
        group("News", vec![member_a, member_b]),
        group("Favourites", vec![copy_fav]),
        group("Kids", vec![copy_kids]),
    ];
    let batch = group_playlist(&cfg(), None, "T", &mut playlist);
    assert_eq!(batch.groups.len(), 1);
    let group = &batch.groups[0];

    assert_eq!(playlist[1].channels.len(), 1);
    assert_eq!(playlist[1].channels[0].header.uuid, shared::utils::create_alias_uuid(&group.group_uuid, "Favourites"));
    assert_eq!(playlist[1].channels[0].header.group.as_ref(), "Favourites");

    assert_eq!(playlist[2].channels.len(), 1);
    assert_eq!(playlist[2].channels[0].header.uuid, shared::utils::create_alias_uuid(&group.group_uuid, "Kids"));
    assert_eq!(playlist[2].channels[0].header.group.as_ref(), "Kids");
}

#[test]
fn multiple_copies_in_same_alias_group_keep_only_one_group_channel_copy() {
    let member_a = live("solis", "1", "ZDF HD");
    let copy_a = mapper_copy(&member_a, "Favourites");
    let member_b = live("korath", "7", "ZDF FHD");
    let copy_b = mapper_copy(&member_b, "Favourites");
    let mut playlist = vec![group("News", vec![member_a, member_b]), group("Favourites", vec![copy_a, copy_b])];
    let batch = group_playlist(&cfg(), None, "T", &mut playlist);
    assert_eq!(batch.groups.len(), 1);
    let group = &batch.groups[0];

    // Favourites should have only ONE group copy, not two duplicate rows
    assert_eq!(playlist[1].channels.len(), 1);
    assert_eq!(playlist[1].channels[0].header.uuid, shared::utils::create_alias_uuid(&group.group_uuid, "Favourites"));
}

#[test]
fn copy_in_deferred_placement_destination_group_is_dropped() {
    let member_a = live("solis", "1", "ZDF HD");
    let copy_a = mapper_copy(&member_a, "Favourites");
    let member_b = live("korath", "7", "ZDF FHD");
    let mut playlist = vec![group("News", vec![member_a, member_b]), group("Favourites", vec![copy_a])];
    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.auto_overrides.push(AutoGroupOverrideDto {
        auto_key: "zdf".into(),
        playlist_group: Some("Favourites".into()),
        ..Default::default()
    });
    let batch = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist);
    assert_eq!(batch.groups.len(), 1);
    let group = &batch.groups[0];

    // Group channel is placed in Favourites, so the copy in Favourites is dropped
    let fav_group = playlist.iter().find(|g| g.title.as_ref() == "Favourites").expect("favourites");
    assert_eq!(fav_group.channels.len(), 1);
    assert_eq!(fav_group.channels[0].header.uuid, group.group_uuid);
}

#[test]
fn duplicate_manual_group_ids_keep_the_first_group() {
    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.groups.push(ManualFailoverGroupDto {
        id: "zdf".into(),
        name: "zdf".into(),
        members: vec![
            ChannelMemberRefDto { input: "solis".into(), stream_id: "1".into() }.into(),
            ChannelMemberRefDto { input: "korath".into(), stream_id: "7".into() }.into(),
        ],
        ..Default::default()
    });
    overrides.groups.push(ManualFailoverGroupDto {
        id: "zdf".into(),
        name: "zdf".into(),
        members: vec![
            ChannelMemberRefDto { input: "veyra".into(), stream_id: "3".into() }.into(),
            ChannelMemberRefDto { input: "other".into(), stream_id: "4".into() }.into(),
        ],
        ..Default::default()
    });
    let mut playlist = vec![group(
        "News",
        vec![
            live("solis", "1", "ZDF HD"),
            live("korath", "7", "ZDF FHD"),
            live("veyra", "3", "ARD"),
            live("other", "4", "RTL"),
        ],
    )];

    let pending = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist).groups;

    let manual: Vec<_> = pending.iter().filter(|group| group.key.as_ref() == "zdf").collect();
    assert_eq!(manual.len(), 1, "a duplicate manual id must materialize only once");
    let inputs: Vec<_> = manual[0].members.iter().map(|m| m.header.input_name.to_string()).collect();
    assert_eq!(inputs, vec!["solis", "korath"], "the first group with this id wins");
    assert!(playlist[0].channels.iter().any(|c| c.header.title.as_ref() == "ARD"));
    assert!(playlist[0].channels.iter().any(|c| c.header.title.as_ref() == "RTL"));
}

#[test]
fn copy_in_a_differently_cased_group_merges_with_the_group_channel() {
    let first = live("solis", "1", "ZDF HD");
    let mut copy = first.clone();
    copy.header.group = "news".intern();
    let mut playlist = vec![group("News", vec![first, live("korath", "7", "ZDF FHD")]), group("news", vec![copy])];

    let pending = group_playlist(&cfg(), None, "T", &mut playlist).groups;

    assert_eq!(pending.len(), 1);
    assert!(
        playlist.iter().all(|group| group.title.as_ref() != "news"),
        "a copy in a group that normalizes to the group channel's group must be dropped"
    );
}

fn entry<'a>(
    member_ref: &'a ChannelMemberRefDto,
    name: &'a str,
    title: &'a str,
    playlist_group: &'a str,
    epg_channel_id: Option<&'a str>,
    natural_key: Option<&'a str>,
    dsl_forced: bool,
) -> CatalogEntry<'a> {
    CatalogEntry { member_ref, natural_key, dsl_forced, epg_channel_id, name, title, playlist_group }
}

fn dyn_sel() -> MemberSelectorDto { MemberSelectorDto::default() }

fn report(
    group: &str,
    manual: bool,
    index: usize,
    selector: MemberSelectorDto,
    status: SelectorStatus,
    matched: Vec<ChannelMemberRefDto>,
) -> SelectorReportDto {
    SelectorReportDto { group: group.into(), manual, index, selector, status, matched }
}

#[test]
fn manual_selector_statuses_resolved_unresolved_ambiguous_and_invalid() {
    let refs = [rf("a", "1"), rf("b", "2"), rf("c", "3")];
    let catalog = [
        entry(&refs[0], "Sport 1", "Sport One", "Sports", Some("sport1.de"), None, false),
        entry(&refs[1], "Sport 2", "Sport Two", "Sports", Some("sport2.de"), None, false),
        entry(&refs[2], "News 1", "News One", "News", None, None, false),
    ];

    let mut overrides = TargetFailoverOverridesDto::new("T");
    let sel_resolved = MemberSelectorDto {
        input: " a ".into(),
        name: Some("Sport 1".into()),
        title: Some("Sport One".into()),
        group: Some("Sports".into()),
        epg_channel_id: Some("SPORT1.DE".into()),
        ..dyn_sel()
    };
    let sel_unresolved = MemberSelectorDto { name: Some("Missing".into()), ..dyn_sel() };
    let sel_ambiguous = MemberSelectorDto { group: Some("Sports".into()), ..dyn_sel() };
    let sel_no_input = MemberSelectorDto { stream_id: Some("1".into()), ..dyn_sel() };
    let sel_with_other =
        MemberSelectorDto { input: "a".into(), stream_id: Some("1".into()), name: Some("Sport 1".into()), ..dyn_sel() };
    let sel_bad_regex = MemberSelectorDto { name_regex: Some("(".into()), ..dyn_sel() };
    let sel_empty = dyn_sel();
    let sel_regex_zero = MemberSelectorDto { name_regex: Some("^Nope".into()), ..dyn_sel() };
    let sel_news = MemberSelectorDto { name: Some("News 1".into()), ..dyn_sel() };

    overrides.groups.push(ManualFailoverGroupDto {
        id: "mix".into(),
        name: "Mix".into(),
        members: vec![
            sel_resolved.clone(),
            sel_unresolved.clone(),
            sel_ambiguous.clone(),
            sel_no_input.clone(),
            sel_with_other.clone(),
            sel_bad_regex.clone(),
            sel_empty.clone(),
            sel_regex_zero.clone(),
            sel_news.clone(),
        ],
        ..Default::default()
    });
    // Duplicate manual id must not expand selectors or emit reports.
    overrides.groups.push(ManualFailoverGroupDto {
        id: "mix".into(),
        name: "Mix Dup".into(),
        members: vec![MemberSelectorDto { name: Some("DuplicateIgnored".into()), ..dyn_sel() }],
        ..Default::default()
    });

    let resolution = resolve_failover_groups(&cfg(), Some(&overrides), &catalog);
    assert_eq!(resolution.candidates.len(), 1);
    assert_eq!(resolution.candidates[0].entries, vec![0, 2]);
    assert_eq!(
        resolution.diagnostics.selector_reports,
        vec![
            report("mix", true, 0, sel_resolved, SelectorStatus::Resolved, vec![rf("a", "1")]),
            report("mix", true, 1, sel_unresolved, SelectorStatus::Unresolved, Vec::new()),
            report("mix", true, 2, sel_ambiguous, SelectorStatus::Ambiguous, vec![rf("a", "1"), rf("b", "2")]),
            report("mix", true, 3, sel_no_input, SelectorStatus::Unresolved, Vec::new()),
            report("mix", true, 4, sel_with_other, SelectorStatus::Unresolved, Vec::new()),
            report("mix", true, 5, sel_bad_regex, SelectorStatus::Unresolved, Vec::new()),
            report("mix", true, 6, sel_empty, SelectorStatus::Unresolved, Vec::new()),
            report("mix", true, 7, sel_regex_zero, SelectorStatus::Unresolved, Vec::new()),
            report("mix", true, 8, sel_news, SelectorStatus::Resolved, vec![rf("c", "3")]),
        ]
    );
}

#[test]
fn regex_selector_sorts_by_name_input_stream_id_and_keeps_whitespace() {
    let refs = [rf("b", "2"), rf("a", "9"), rf("a", "2"), rf("c", "1"), rf("a", "3")];
    let catalog = [
        entry(&refs[0], "Alpha", "Alpha", "G", None, None, false),
        entry(&refs[1], "Alpha", "Alpha", "G", None, None, false),
        entry(&refs[2], "Alpha", "Alpha", "G", None, None, false),
        entry(&refs[3], "Beta HD", "Beta HD", "G", None, None, false),
        entry(&refs[4], "BetaHD", "BetaHD", "G", None, None, false),
    ];

    let mut overrides = TargetFailoverOverridesDto::new("T");
    let re_alpha = MemberSelectorDto { name_regex: Some("^Alpha$".into()), ..dyn_sel() };
    let re_beta_space = MemberSelectorDto { name_regex: Some(" HD$".into()), ..dyn_sel() };
    overrides.groups.push(ManualFailoverGroupDto {
        id: "sorted".into(),
        name: "Sorted".into(),
        members: vec![re_alpha.clone(), re_beta_space.clone()],
        ..Default::default()
    });

    let resolution = resolve_failover_groups(&cfg(), Some(&overrides), &catalog);
    assert_eq!(resolution.candidates.len(), 1);
    let member_refs: Vec<_> = resolution.candidates[0].entries.iter().map(|&i| catalog[i].member_ref.clone()).collect();
    assert_eq!(member_refs, vec![rf("a", "2"), rf("a", "9"), rf("b", "2"), rf("c", "1")]);
    assert_eq!(resolution.diagnostics.selector_reports[0].matched, vec![rf("a", "2"), rf("a", "9"), rf("b", "2")]);
    assert_eq!(resolution.diagnostics.selector_reports[1].matched, vec![rf("c", "1")]);
}

#[test]
fn excluded_is_skipped_for_dynamic_selectors_but_not_static_refs() {
    let refs = [rf("p", "1"), rf("p", "2"), rf("p", "3"), rf("p", "4"), rf("p", "5")];
    let catalog = [
        entry(&refs[0], "S1", "S1", "G", None, None, false),
        entry(&refs[1], "S2", "S2", "G", None, None, false),
        entry(&refs[2], "D Excluded", "D Excluded", "G", None, None, false),
        entry(&refs[3], "D Keep 1", "D Keep 1", "G", None, None, false),
        entry(&refs[4], "D Keep 2", "D Keep 2", "G", None, None, false),
    ];

    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.excluded.push(rf("p", "1"));
    overrides.excluded.push(rf("p", "3"));
    overrides.groups.push(ManualFailoverGroupDto {
        id: "static-grp".into(),
        name: "Static".into(),
        members: vec![rf("p", "1").into(), rf("p", "2").into()],
        ..Default::default()
    });
    overrides.groups.push(ManualFailoverGroupDto {
        id: "dyn-grp".into(),
        name: "Dyn".into(),
        members: vec![
            MemberSelectorDto { name: Some("D Excluded".into()), ..dyn_sel() },
            MemberSelectorDto { name_regex: Some("^D ".into()), ..dyn_sel() },
        ],
        ..Default::default()
    });

    let resolution = resolve_failover_groups(&cfg(), Some(&overrides), &catalog);
    assert_eq!(resolution.candidates.len(), 2);
    assert_eq!(resolution.candidates[0].entries, vec![0, 1]);
    assert_eq!(resolution.candidates[1].entries, vec![3, 4]);
    assert_eq!(resolution.diagnostics.selector_reports[0].status, SelectorStatus::Unresolved);
    assert_eq!(resolution.diagnostics.selector_reports[1].status, SelectorStatus::Resolved);
    assert_eq!(resolution.diagnostics.selector_reports[1].matched, vec![rf("p", "4"), rf("p", "5")]);
}

#[test]
fn duplicate_members_within_manual_group_keep_first_position() {
    let refs = [rf("p", "1"), rf("p", "2")];
    let catalog =
        [entry(&refs[0], "One", "One", "G", None, None, false), entry(&refs[1], "Two", "Two", "G", None, None, false)];

    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.groups.push(ManualFailoverGroupDto {
        id: "dedup".into(),
        name: "Dedup".into(),
        shared: true,
        members: vec![
            MemberSelectorDto { name: Some("Two".into()), ..dyn_sel() },
            rf("p", "2").into(),
            MemberSelectorDto { name_regex: Some("^(One|Two)$".into()), ..dyn_sel() },
            rf("p", "1").into(),
        ],
        ..Default::default()
    });

    let resolution = resolve_failover_groups(&cfg(), Some(&overrides), &catalog);
    assert_eq!(resolution.candidates.len(), 1);
    assert_eq!(resolution.candidates[0].entries, vec![1, 0]);
    assert_eq!(resolution.candidates[0].unresolved, Vec::new());
    assert_eq!(resolution.diagnostics.conflicting_refs, Vec::new());
    assert_eq!(resolution.diagnostics.unresolved_refs, Vec::new());
}

#[test]
fn manual_mode_builds_no_natural_buckets_and_keeps_dsl_forced() {
    let refs = [rf("a", "1"), rf("b", "2"), rf("a", "3"), rf("b", "4"), rf("a", "5"), rf("b", "6")];
    let catalog = [
        entry(&refs[0], "ZDF HD", "ZDF HD", "News", None, Some("zdf"), false),
        entry(&refs[1], "ZDF FHD", "ZDF FHD", "News", None, Some("zdf"), false),
        entry(&refs[2], "Forced 1", "Forced 1", "News", None, Some("forced"), true),
        entry(&refs[3], "Forced 2", "Forced 2", "News", None, Some("forced"), true),
        entry(&refs[4], "Man 1", "Man 1", "News", None, Some("man"), false),
        entry(&refs[5], "Man 2", "Man 2", "News", None, Some("man"), false),
    ];

    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.groups.push(ManualFailoverGroupDto {
        id: "manual".into(),
        name: "Manual".into(),
        members: vec![rf("a", "5").into(), rf("b", "6").into()],
        ..Default::default()
    });
    overrides.auto_overrides.push(AutoGroupOverrideDto {
        auto_key: "zdf".into(),
        order: vec![MemberSelectorDto { name: Some("ZDF FHD".into()), ..dyn_sel() }],
        ..Default::default()
    });

    let mut config = cfg();
    config.mode = FailoverGroupingMode::Manual;
    let resolution = resolve_failover_groups(&config, Some(&overrides), &catalog);

    let keys: Vec<_> = resolution.candidates.iter().map(|c| (c.origin, c.key.as_str())).collect();
    assert_eq!(keys, vec![(CandidateOrigin::Manual, "manual"), (CandidateOrigin::Auto, "forced")]);
    assert_eq!(resolution.candidates[1].entries, vec![2, 3]);
    assert_eq!(resolution.diagnostics.stale_auto_overrides, vec!["zdf".to_string()]);
    assert_eq!(resolution.diagnostics.selector_reports, Vec::new());
}

#[test]
fn shared_manual_groups_share_claims_for_issue_example() {
    let refs = [rf("p", "a"), rf("p", "b")];
    let catalog = [
        entry(&refs[0], "Chan A", "Chan A", "G", None, Some("same"), false),
        entry(&refs[1], "Chan B", "Chan B", "G", None, Some("same"), false),
    ];

    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.groups.push(ManualFailoverGroupDto {
        id: "group-a".into(),
        name: "Group A".into(),
        shared: true,
        members: vec![rf("p", "a").into(), rf("p", "b").into()],
        ..Default::default()
    });
    overrides.groups.push(ManualFailoverGroupDto {
        id: "group-b".into(),
        name: "Group B".into(),
        shared: true,
        members: vec![rf("p", "b").into(), rf("p", "a").into()],
        ..Default::default()
    });

    let resolution = resolve_failover_groups(&cfg(), Some(&overrides), &catalog);
    assert_eq!(resolution.candidates.len(), 2);
    assert_eq!(resolution.candidates[0].key, "group-a");
    assert_eq!(resolution.candidates[0].entries, vec![0, 1]);
    assert_eq!(resolution.candidates[1].key, "group-b");
    assert_eq!(resolution.candidates[1].entries, vec![1, 0]);
    assert!(resolution.diagnostics.is_empty());
}

#[test]
fn shared_vs_non_shared_conflict_reports_and_skips_correctly() {
    let refs = [rf("p", "1"), rf("p", "2"), rf("p", "3"), rf("p", "4"), rf("p", "5")];
    let catalog = [
        entry(&refs[0], "One", "One", "G", None, None, false),
        entry(&refs[1], "Two", "Two", "G", None, None, false),
        entry(&refs[2], "Three", "Three", "G", None, None, false),
        entry(&refs[3], "Four", "Four", "G", None, None, false),
        entry(&refs[4], "Five", "Five", "G", None, None, false),
    ];

    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.groups.push(ManualFailoverGroupDto {
        id: "shared-first".into(),
        name: "Shared".into(),
        shared: true,
        members: vec![rf("p", "1").into(), rf("p", "2").into()],
        ..Default::default()
    });
    // Non-shared group tries static (goes to unresolved), single-match dynamic (Resolved report + conflicting_refs),
    // and regex (silently skips p/1 and p/2, claims p/3 and p/4).
    let sel_single = MemberSelectorDto { name: Some("One".into()), ..dyn_sel() };
    let sel_regex = MemberSelectorDto { name_regex: Some("^(One|Three|Four)$".into()), ..dyn_sel() };
    overrides.groups.push(ManualFailoverGroupDto {
        id: "exclusive-second".into(),
        name: "Exclusive".into(),
        shared: false,
        members: vec![rf("p", "2").into(), sel_single.clone(), sel_regex.clone()],
        ..Default::default()
    });
    // Exclusive group claims p/5? Wait: let exclusive-third claim p/3 (already exclusive) and check shared cannot take it.
    overrides.groups.push(ManualFailoverGroupDto {
        id: "shared-after-exclusive".into(),
        name: "Shared2".into(),
        shared: true,
        members: vec![MemberSelectorDto { name: Some("Three".into()), ..dyn_sel() }, rf("p", "5").into()],
        ..Default::default()
    });

    let resolution = resolve_failover_groups(&cfg(), Some(&overrides), &catalog);
    assert_eq!(resolution.candidates.len(), 2);
    assert_eq!(resolution.candidates[1].key, "exclusive-second");
    // "Four" (3) sorts before "Three" (2) by name.
    assert_eq!(resolution.candidates[1].entries, vec![3, 2]);
    assert_eq!(resolution.candidates[1].unresolved, vec![rf("p", "2")]);

    assert_eq!(resolution.diagnostics.conflicting_refs, vec![rf("p", "1"), rf("p", "3")]);
    assert_eq!(
        resolution.diagnostics.unresolved_refs,
        vec![UnresolvedRefDto { group: "exclusive-second".into(), member_ref: rf("p", "2") }]
    );
    assert_eq!(
        resolution.diagnostics.inactive_manual_groups,
        vec![InactiveManualGroupDto { id: "shared-after-exclusive".into(), resolved: 1 }]
    );
    assert_eq!(resolution.diagnostics.selector_reports[0].status, SelectorStatus::Resolved);
    assert_eq!(resolution.diagnostics.selector_reports[0].matched, vec![rf("p", "1")]);
    assert_eq!(resolution.diagnostics.selector_reports[1].status, SelectorStatus::Resolved);
    assert_eq!(resolution.diagnostics.selector_reports[1].matched, vec![rf("p", "4"), rf("p", "1"), rf("p", "3")]);
}

#[test]
fn inactive_shared_group_releases_only_its_own_claim() {
    let refs = [rf("p", "1"), rf("p", "2"), rf("p", "3"), rf("p", "4")];
    let catalog = [
        entry(&refs[0], "One", "One", "G", None, None, false),
        entry(&refs[1], "Two", "Two", "G", None, None, false),
        entry(&refs[2], "Three", "Three", "G", None, None, false),
        entry(&refs[3], "Four", "Four", "G", None, None, false),
    ];

    let mut overrides = TargetFailoverOverridesDto::new("T");
    // Active shared group claims p/1 and p/2 (Shared(1)).
    overrides.groups.push(ManualFailoverGroupDto {
        id: "shared-active".into(),
        name: "Shared Active".into(),
        shared: true,
        members: vec![rf("p", "1").into(), rf("p", "2").into()],
        ..Default::default()
    });
    // Inactive shared group claims p/1 (Shared(2)) and p/3 (Shared(1)), Wait: make p/3 missing so only 1 member!
    overrides.groups.push(ManualFailoverGroupDto {
        id: "shared-inactive".into(),
        name: "Shared Inactive".into(),
        shared: true,
        members: vec![rf("p", "1").into(), MemberSelectorDto { name: Some("Missing".into()), ..dyn_sel() }],
        ..Default::default()
    });
    // Exclusive group still cannot take p/1 (Shared(1) remains held by shared-active), so it fails and releases p/3.
    overrides.groups.push(ManualFailoverGroupDto {
        id: "exclusive-blocked".into(),
        name: "Exclusive Blocked".into(),
        shared: false,
        members: vec![MemberSelectorDto { name: Some("One".into()), ..dyn_sel() }, rf("p", "3").into()],
        ..Default::default()
    });
    // Later group can take p/3 (released by exclusive-blocked) and p/4, and another shared group can still share p/1.
    overrides.groups.push(ManualFailoverGroupDto {
        id: "shared-later".into(),
        name: "Shared Later".into(),
        shared: true,
        members: vec![rf("p", "1").into(), rf("p", "3").into(), rf("p", "4").into()],
        ..Default::default()
    });

    let resolution = resolve_failover_groups(&cfg(), Some(&overrides), &catalog);
    assert_eq!(resolution.candidates.len(), 2);
    assert_eq!(resolution.candidates[0].key, "shared-active");
    assert_eq!(resolution.candidates[0].entries, vec![0, 1]);
    assert_eq!(resolution.candidates[1].key, "shared-later");
    assert_eq!(resolution.candidates[1].entries, vec![0, 2, 3]);
    assert_eq!(
        resolution.diagnostics.inactive_manual_groups,
        vec![
            InactiveManualGroupDto { id: "shared-inactive".into(), resolved: 1 },
            InactiveManualGroupDto { id: "exclusive-blocked".into(), resolved: 1 },
        ]
    );
    assert_eq!(resolution.diagnostics.conflicting_refs, vec![rf("p", "1")]);
}

#[test]
fn priority_policy_member_order_is_independent_of_catalog_order() {
    let refs = [rf("b", "2"), rf("a", "1"), rf("c", "3"), rf("a", "4"), rf("d", "5")];
    let base_catalog = [
        entry(&refs[0], "Show", "Show B", "G", None, None, false),
        entry(&refs[1], "Show", "Show A", "G", None, None, false),
        entry(&refs[2], "First", "First", "G", None, None, false),
        entry(&refs[3], "Exact", "Exact", "G", None, None, false),
        entry(&refs[4], "Last", "Last", "G", None, None, false),
    ];

    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.groups.push(ManualFailoverGroupDto {
        id: "prio".into(),
        name: "Priority".into(),
        policy: Some(FailoverGroupPolicy::Priority),
        members: vec![
            rf("c", "3").into(),
            MemberSelectorDto { name_regex: Some("^Show$".into()), ..dyn_sel() },
            MemberSelectorDto { title: Some("Exact".into()), ..dyn_sel() },
            rf("d", "5").into(),
        ],
        ..Default::default()
    });

    let expected = vec![rf("c", "3"), rf("a", "1"), rf("b", "2"), rf("a", "4"), rf("d", "5")];
    let mut permuted = base_catalog.to_vec();
    for rot in 0..permuted.len() {
        let mut rotated = permuted.clone();
        rotated.rotate_left(rot);
        let resolution = resolve_failover_groups(&cfg(), Some(&overrides), &rotated);
        let got: Vec<_> = resolution.candidates[0].entries.iter().map(|&i| rotated[i].member_ref.clone()).collect();
        assert_eq!(got, expected, "rotation {rot}");
    }
    permuted.reverse();
    let resolution = resolve_failover_groups(&cfg(), Some(&overrides), &permuted);
    let got: Vec<_> = resolution.candidates[0].entries.iter().map(|&i| permuted[i].member_ref.clone()).collect();
    assert_eq!(got, expected, "reversed catalog");
}

#[test]
fn auto_order_dynamic_selectors_are_scoped_to_bucket_and_report_only_final_pass() {
    let refs = [
        rf("a", "1"),
        rf("b", "2"),
        rf("c", "3"),
        rf("d", "4"),
        rf("e", "5"),
        rf("a", "9"),
        rf("b", "8"),
        rf("a", "10"),
        rf("b", "11"),
    ];
    let catalog = [
        entry(&refs[0], "ZDF HD", "ZDF HD", "News", None, Some("zdf"), false),
        entry(&refs[1], "ZDF FHD", "ZDF FHD", "News", None, Some("zdf"), false),
        entry(&refs[2], "ZDF Plus", "ZDF Plus", "News", None, Some("zdf"), false),
        entry(&refs[3], "ZDF Extra", "ZDF Extra", "News", None, Some("other"), false),
        entry(&refs[4], "Extra 2", "Extra 2", "News", None, Some("other2"), false),
        entry(&refs[5], "ARD HD", "ARD HD", "News", None, Some("ard"), false),
        entry(&refs[6], "ARD", "ARD", "News", None, Some("ard"), false),
        entry(&refs[7], "RTL 1", "RTL 1", "News", None, Some("rtl"), false),
        entry(&refs[8], "RTL 2", "RTL 2", "News", None, Some("rtl"), false),
    ];

    let mut overrides = TargetFailoverOverridesDto::new("T");
    // Stale auto override (no bucket) must NOT produce any SelectorReportDto.
    overrides.auto_overrides.push(AutoGroupOverrideDto {
        auto_key: "gone".into(),
        order: vec![MemberSelectorDto { name: Some("ZDF HD".into()), ..dyn_sel() }],
        ..Default::default()
    });
    // Unproductive auto override: claims e/5, removes a/9 and b/8 -> fewer than MIN_GROUP_MEMBERS -> released in final_buckets loop.
    // Its order selector is reported ONLY once from the final pass (with e/5 released -> Unresolved), not from final_buckets' loop.
    let ord_ard = MemberSelectorDto { name: Some("Extra 2".into()), ..dyn_sel() };
    overrides.auto_overrides.push(AutoGroupOverrideDto {
        auto_key: "ard".into(),
        remove: vec![rf("a", "9"), rf("b", "8")],
        add: vec![rf("e", "5")],
        order: vec![ord_ard.clone()],
        ..Default::default()
    });
    // Disabled auto override must NOT produce any SelectorReportDto.
    overrides.auto_overrides.push(AutoGroupOverrideDto {
        auto_key: "rtl".into(),
        disabled: true,
        order: vec![MemberSelectorDto { name: Some("RTL 1".into()), ..dyn_sel() }],
        ..Default::default()
    });
    // Effective override for zdf: removes c/3, adds d/4, orders with dynamic selectors scoped to zdf bucket.
    let ord_other_bucket = MemberSelectorDto { name: Some("ARD HD".into()), ..dyn_sel() };
    let ord_input = MemberSelectorDto { input: "b".into(), ..dyn_sel() };
    let ord_regex = MemberSelectorDto { name_regex: Some("^ZDF ".into()), ..dyn_sel() };
    let ord_removed = MemberSelectorDto { name: Some("ZDF Plus".into()), ..dyn_sel() };
    overrides.auto_overrides.push(AutoGroupOverrideDto {
        auto_key: "zdf".into(),
        remove: vec![rf("c", "3")],
        add: vec![rf("d", "4")],
        order: vec![ord_other_bucket.clone(), ord_input.clone(), ord_regex.clone(), ord_removed.clone()],
        ..Default::default()
    });
    // Duplicate auto override for zdf must be ignored (no reports).
    overrides.auto_overrides.push(AutoGroupOverrideDto {
        auto_key: "zdf".into(),
        order: vec![MemberSelectorDto { name: Some("ZDF HD".into()), ..dyn_sel() }],
        ..Default::default()
    });

    let resolution = resolve_failover_groups(&cfg(), Some(&overrides), &catalog);
    let zdf = resolution.candidates.iter().find(|c| c.key == "zdf").expect("zdf");
    let zdf_refs: Vec<_> = zdf.entries.iter().map(|&i| catalog[i].member_ref.clone()).collect();
    // ord_input -> b/2 (ZDF FHD); ord_regex -> sorted (ZDF Extra d/4, ZDF FHD b/2 [already used], ZDF HD a/1).
    assert_eq!(zdf_refs, vec![rf("b", "2"), rf("d", "4"), rf("a", "1")]);
    assert_eq!(resolution.diagnostics.dissolved, vec!["rtl".to_string()]);
    assert_eq!(resolution.diagnostics.stale_auto_overrides, vec!["gone".to_string()]);

    assert_eq!(
        resolution.diagnostics.selector_reports,
        vec![
            report("zdf", false, 0, ord_other_bucket, SelectorStatus::Unresolved, Vec::new()),
            report("zdf", false, 1, ord_input, SelectorStatus::Resolved, vec![rf("b", "2")]),
            report(
                "zdf",
                false,
                2,
                ord_regex,
                SelectorStatus::Resolved,
                vec![rf("d", "4"), rf("b", "2"), rf("a", "1")]
            ),
            report("zdf", false, 3, ord_removed, SelectorStatus::Unresolved, Vec::new()),
            report("ard", false, 0, ord_ard, SelectorStatus::Unresolved, Vec::new()),
        ]
    );
}

#[test]
fn shared_manual_groups_issue_example_materialize_distinct_member_uuids() {
    let a = live("p", "a", "Channel A");
    let b = live("p", "b", "Channel B");
    let (orig_a, orig_b) = (a.header.uuid, b.header.uuid);

    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.groups.push(ManualFailoverGroupDto {
        id: "group-a".into(),
        name: "Group A".into(),
        shared: true,
        members: vec![rf("p", "a").into(), rf("p", "b").into()],
        ..Default::default()
    });
    overrides.groups.push(ManualFailoverGroupDto {
        id: "group-b".into(),
        name: "Group B".into(),
        shared: true,
        members: vec![rf("p", "b").into(), rf("p", "a").into()],
        ..Default::default()
    });

    let mut playlist = vec![group("News", vec![a, b])];
    let batch = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist);

    assert_eq!(batch.groups.len(), 2);
    assert_eq!(playlist.len(), 1);
    let channel_uuids: Vec<_> = playlist[0].channels.iter().map(|c| c.header.uuid).collect();
    assert_eq!(channel_uuids, vec![batch.groups[0].group_uuid, batch.groups[1].group_uuid]);

    assert_eq!(refs_of(&batch.groups[0]), vec![pair("p", "a"), pair("p", "b")]);
    assert_eq!(refs_of(&batch.groups[1]), vec![pair("p", "b"), pair("p", "a")]);

    let first_uuids: Vec<_> = batch.groups[0].members.iter().map(|m| m.header.uuid).collect();
    assert_eq!(first_uuids, vec![orig_a, orig_b]);

    let second_uuids: Vec<_> = batch.groups[1].members.iter().map(|m| m.header.uuid).collect();
    assert_eq!(
        second_uuids,
        vec![
            shared::utils::create_alias_uuid(&orig_b, "failover-group|group-b"),
            shared::utils::create_alias_uuid(&orig_a, "failover-group|group-b"),
        ]
    );

    let all_member_uuids: std::collections::HashSet<_> = first_uuids.into_iter().chain(second_uuids).collect();
    assert_eq!(all_member_uuids.len(), 4);
}

#[test]
fn shared_manual_groups_with_representative_conflict_append_second_to_same_group() {
    let a = live("p", "a", "Channel A");
    let orig_a = a.header.uuid;
    let mut b = live("p", "b", "Channel B");
    set_archive(&mut b, 9);
    let mut c = live("p", "c", "Channel C");
    set_archive(&mut c, 3);

    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.groups.push(ManualFailoverGroupDto {
        id: "group-a".into(),
        name: "Group A".into(),
        shared: true,
        members: vec![rf("p", "a").into(), rf("p", "b").into()],
        ..Default::default()
    });
    overrides.groups.push(ManualFailoverGroupDto {
        id: "group-b".into(),
        name: "Group B".into(),
        shared: true,
        members: vec![rf("p", "a").into(), rf("p", "c").into()],
        ..Default::default()
    });

    let mut playlist = vec![group("News", vec![a, b, c])];
    let batch = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist);

    assert_eq!(batch.groups.len(), 2);
    assert_eq!(playlist.len(), 1);
    assert_eq!(playlist[0].title.as_ref(), "News");
    let channel_uuids: Vec<_> = playlist[0].channels.iter().map(|ch| ch.header.uuid).collect();
    assert_eq!(channel_uuids, vec![batch.groups[0].group_uuid, batch.groups[1].group_uuid]);
    let titles: Vec<_> = playlist[0].channels.iter().map(|ch| ch.header.title.as_ref()).collect();
    assert_eq!(titles, vec!["Group A", "Group B"]);
    assert_eq!(archive_of(&playlist[0].channels[0]), Some(9));
    assert_eq!(archive_of(&playlist[0].channels[1]), Some(3));
    assert_eq!(
        batch.groups[1].members[0].header.uuid,
        shared::utils::create_alias_uuid(&orig_a, "failover-group|group-b")
    );
}

#[test]
fn shared_manual_groups_with_playlist_group_override_leave_no_raw_member_rows() {
    let a = live("p", "a", "Channel A");
    let b = live("p", "b", "Channel B");

    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.groups.push(ManualFailoverGroupDto {
        id: "group-a".into(),
        name: "Group A".into(),
        shared: true,
        playlist_group: Some("Custom".into()),
        members: vec![rf("p", "a").into(), rf("p", "b").into()],
        ..Default::default()
    });
    overrides.groups.push(ManualFailoverGroupDto {
        id: "group-b".into(),
        name: "Group B".into(),
        shared: true,
        playlist_group: Some("Custom".into()),
        members: vec![rf("p", "b").into(), rf("p", "a").into()],
        ..Default::default()
    });

    let mut playlist = vec![group("News", vec![a, b])];
    let batch = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist);

    assert_eq!(batch.groups.len(), 2);
    assert_eq!(playlist.len(), 1);
    assert_eq!(playlist[0].title.as_ref(), "Custom");
    assert_eq!(playlist[0].xtream_cluster, XtreamCluster::Live);
    let channel_uuids: Vec<_> = playlist[0].channels.iter().map(|ch| ch.header.uuid).collect();
    assert_eq!(channel_uuids, vec![batch.groups[0].group_uuid, batch.groups[1].group_uuid]);
    assert!(playlist[0].channels.iter().all(|ch| ch.header.failover_group_uuid.is_some()));
}

#[test]
fn favourite_copy_of_shared_member_becomes_copy_of_first_group_only() {
    let a = live("p", "a", "Channel A");
    let copy_a = mapper_copy(&a, "Favourites");
    let b = live("p", "b", "Channel B");

    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.groups.push(ManualFailoverGroupDto {
        id: "group-a".into(),
        name: "Group A".into(),
        shared: true,
        members: vec![rf("p", "a").into(), rf("p", "b").into()],
        ..Default::default()
    });
    overrides.groups.push(ManualFailoverGroupDto {
        id: "group-b".into(),
        name: "Group B".into(),
        shared: true,
        members: vec![rf("p", "b").into(), rf("p", "a").into()],
        ..Default::default()
    });

    let mut playlist = vec![group("News", vec![a, b]), group("Favourites", vec![copy_a])];
    let batch = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist);

    assert_eq!(batch.groups.len(), 2);
    assert_eq!(playlist.len(), 2);
    assert_eq!(playlist[1].title.as_ref(), "Favourites");
    assert_eq!(playlist[1].channels.len(), 1);
    let fav_item = &playlist[1].channels[0];
    assert_eq!(fav_item.header.failover_group_uuid, Some(batch.groups[0].group_uuid));
    assert_eq!(fav_item.header.uuid, shared::utils::create_alias_uuid(&batch.groups[0].group_uuid, "Favourites"));
}

#[test]
fn deferred_placement_does_not_go_into_same_titled_vod_group() {
    let mut vod_item = live("v", "99", "Movie One");
    vod_item.header.item_type = PlaylistItemType::Video;
    vod_item.header.xtream_cluster = XtreamCluster::Video;
    vod_item.header.group = "Movies".intern();
    let vod_group = PlaylistGroup {
        id: 10,
        title: "Movies".intern(),
        channels: vec![vod_item],
        xtream_cluster: XtreamCluster::Video,
    };

    let live_group = group("News", vec![live("p", "a", "Channel A"), live("p", "b", "Channel B")]);
    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.groups.push(ManualFailoverGroupDto {
        id: "live-in-movies".into(),
        name: "Live In Movies".into(),
        playlist_group: Some("Movies".into()),
        members: vec![rf("p", "a").into(), rf("p", "b").into()],
        ..Default::default()
    });

    let mut playlist = vec![vod_group, live_group];
    let batch = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist);

    assert_eq!(batch.groups.len(), 1);
    assert_eq!(playlist.len(), 2);
    assert_eq!(playlist[0].xtream_cluster, XtreamCluster::Video);
    assert_eq!(playlist[0].title.as_ref(), "Movies");
    assert_eq!(playlist[0].channels.len(), 1);
    assert_eq!(playlist[0].channels[0].header.id.as_ref(), "99");

    assert_eq!(playlist[1].xtream_cluster, XtreamCluster::Live);
    assert_eq!(playlist[1].title.as_ref(), "Movies");
    assert_eq!(playlist[1].channels.len(), 1);
    assert_eq!(playlist[1].channels[0].header.uuid, batch.groups[0].group_uuid);
}

#[test]
fn locked_override_applied_to_both_shared_groups() {
    use shared::model::{FieldDelta, ItemOverride};
    use std::sync::Arc;

    let a = live("p", "a", "Channel A");
    let b = live("p", "b", "Channel B");
    let c = live("p", "c", "Channel C");
    let (orig_a, orig_b) = (a.header.uuid, b.header.uuid);

    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.groups.push(ManualFailoverGroupDto {
        id: "group-a".into(),
        name: "Group A".into(),
        shared: true,
        members: vec![rf("p", "a").into(), rf("p", "b").into()],
        ..Default::default()
    });
    overrides.groups.push(ManualFailoverGroupDto {
        id: "group-b".into(),
        name: "Group B".into(),
        shared: true,
        members: vec![rf("p", "b").into(), rf("p", "a").into()],
        ..Default::default()
    });
    overrides.groups.push(ManualFailoverGroupDto {
        id: "group-c".into(),
        name: "Group C".into(),
        shared: true,
        members: vec![rf("p", "a").into(), rf("p", "c").into()],
        ..Default::default()
    });

    let mut playlist = vec![group("News", vec![a, b, c])];
    let batch = group_playlist(&cfg(), Some(&overrides), "T", &mut playlist);
    assert_eq!(batch.groups.len(), 3);

    let mut locked = std::collections::HashMap::from([
        (
            orig_a,
            Arc::new(ItemOverride {
                chno: FieldDelta::Set(101),
                name: FieldDelta::Set("Locked A".into()),
                ..Default::default()
            }),
        ),
        (
            orig_b,
            Arc::new(ItemOverride {
                chno: FieldDelta::Set(202),
                name: FieldDelta::Set("Locked B".into()),
                ..Default::default()
            }),
        ),
    ]);

    crate::processor::lock_group_representatives(&batch.groups, &mut locked);
    crate::processor::reapply_to_groups(&mut playlist, &locked);

    let find_channel = |group_uuid| {
        playlist[0].channels.iter().find(|ch| ch.header.uuid == group_uuid).expect("group channel in playlist")
    };
    let ch_a = find_channel(batch.groups[0].group_uuid);
    let ch_b = find_channel(batch.groups[1].group_uuid);
    let ch_c = find_channel(batch.groups[2].group_uuid);
    assert_eq!((ch_a.header.chno, ch_a.header.name.as_ref()), (101, "Locked A"));
    assert_eq!((ch_b.header.chno, ch_b.header.name.as_ref()), (202, "Locked B"));
    assert_eq!((ch_c.header.chno, ch_c.header.name.as_ref()), (101, "Locked A"));
}

#[test]
fn favourite_alias_before_original_keeps_identity_once_in_catalog() {
    let original = live("p", "42", "Sport 1");
    let mut fav_alias = original.clone();
    fav_alias.header.uuid = shared::utils::create_alias_uuid(&original.header.uuid, "Favourites");
    fav_alias.header.group = "Favourites".intern();

    let mut playlist = vec![group("Favourites", vec![fav_alias]), group("News", vec![original])];
    let (candidates, _, catalog_from_collect, copies) = collect_group_candidates(&cfg(), None, &playlist);
    assert!(candidates.is_empty());
    assert_eq!(copies.len(), 1);
    assert_eq!(catalog_from_collect.len(), 1);
    assert_eq!(catalog_from_collect[0].member_ref, rf("p", "42"));
    assert_eq!(catalog_from_collect[0].playlist_group.as_ref(), "Favourites");

    let batch = group_playlist(&cfg(), None, "T", &mut playlist);
    assert_eq!(batch.catalog.len(), 1);
    assert_eq!(batch.catalog[0].member_ref, rf("p", "42"));
}

fn managed_with_chno(input: &str, stream_id: &str, title: &str, key: &str, chno: u32) -> PlaylistItem {
    let mut item = managed(input, stream_id, title, key);
    item.header.chno = chno;
    item
}

#[test]
fn forced_group_keeps_first_nonzero_member_chno_when_first_is_zero() {
    let a = managed_with_chno("solis", "1", "Match 1", "match-1", 0);
    let b = managed_with_chno("korath", "2", "Match 1", "match-1", 105);
    let mut playlist = vec![group("Sports", vec![a, b])];

    let batch = group_playlist(&cfg(), None, "T", &mut playlist);

    assert_eq!(batch.groups.len(), 1);
    assert_eq!(playlist[0].channels.len(), 1);
    assert_eq!(playlist[0].channels[0].header.chno, 105);
}

#[test]
fn forced_group_with_all_zero_chno_keeps_zero() {
    let a = managed_with_chno("solis", "1", "Match 1", "match-1", 0);
    let b = managed_with_chno("korath", "2", "Match 1", "match-1", 0);
    let mut playlist = vec![group("Sports", vec![a, b])];

    let batch = group_playlist(&cfg(), None, "T", &mut playlist);

    assert_eq!(batch.groups.len(), 1);
    assert_eq!(playlist[0].channels.len(), 1);
    assert_eq!(playlist[0].channels[0].header.chno, 0);
}

#[test]
fn forced_group_picks_first_nonzero_chno_in_member_order() {
    let a = managed_with_chno("solis", "1", "Match 1", "match-1", 101);
    let b = managed_with_chno("korath", "2", "Match 1", "match-1", 202);
    let mut playlist = vec![group("Sports", vec![a.clone(), b.clone()])];

    let batch = group_playlist(&cfg(), None, "T", &mut playlist);
    assert_eq!(batch.groups.len(), 1);
    assert_eq!(playlist[0].channels[0].header.chno, 101);

    let mut overrides = TargetFailoverOverridesDto::new("T");
    overrides.auto_overrides.push(AutoGroupOverrideDto {
        auto_key: "match-1".into(),
        order: vec![rf("korath", "2").into()],
        ..Default::default()
    });
    let mut reordered_playlist = vec![group("Sports", vec![a, b])];
    let reordered_batch = group_playlist(&cfg(), Some(&overrides), "T", &mut reordered_playlist);
    assert_eq!(reordered_batch.groups.len(), 1);
    assert_eq!(reordered_playlist[0].channels[0].header.chno, 202);
}

#[test]
fn forced_group_chno_override_wins_over_derived_number() {
    use shared::model::{FieldDelta, ItemOverride};
    use std::sync::Arc;

    let a = managed_with_chno("solis", "1", "Match 1", "match-1", 101);
    let b = managed_with_chno("korath", "2", "Match 1", "match-1", 202);
    let rep_uuid = a.header.uuid;
    let mut playlist = vec![group("Sports", vec![a, b])];

    let batch = group_playlist(&cfg(), None, "T", &mut playlist);
    assert_eq!(batch.groups.len(), 1);
    assert_eq!(playlist[0].channels[0].header.chno, 101);

    let mut locked = std::collections::HashMap::from([(
        rep_uuid,
        Arc::new(ItemOverride { chno: FieldDelta::Set(999), ..Default::default() }),
    )]);
    crate::processor::lock_group_representatives(&batch.groups, &mut locked);
    crate::processor::reapply_to_groups(&mut playlist, &locked);

    assert_eq!(playlist[0].channels[0].header.chno, 999);
}

#[test]
fn automatic_unforced_group_clears_member_chno_to_zero() {
    let mut a = live("solis", "1", "ZDF HD");
    a.header.chno = 101;
    let mut b = live("korath", "7", "ZDF FHD");
    b.header.chno = 202;
    let mut playlist = vec![group("News", vec![a, b])];

    let batch = group_playlist(&cfg(), None, "T", &mut playlist);

    assert_eq!(batch.groups.len(), 1);
    assert_eq!(playlist[0].channels[0].header.chno, 0);
}

#[test]
fn forced_group_copy_clears_chno_to_zero() {
    let a = managed_with_chno("solis", "1", "Match 1", "match-1", 105);
    let copy_a = mapper_copy(&a, "Favourites");
    let b = managed_with_chno("korath", "2", "Match 1", "match-1", 202);
    let mut playlist = vec![group("Sports", vec![a, b]), group("Favourites", vec![copy_a])];

    let batch = group_playlist(&cfg(), None, "T", &mut playlist);

    assert_eq!(batch.groups.len(), 1);
    assert_eq!(playlist[0].channels.len(), 1);
    assert_eq!(playlist[0].channels[0].header.chno, 105);
    assert_eq!(playlist[1].channels.len(), 1);
    assert_eq!(playlist[1].channels[0].header.failover_group_uuid, Some(batch.groups[0].group_uuid));
    assert_eq!(playlist[1].channels[0].header.chno, 0);
}

/// Input, channel number, and whether the row is a group channel.
type ChannelRow = (String, u32, bool);

#[test]
fn keep_members_leaves_them_behind_the_group_channel_with_own_ids() {
    let playlist = || {
        let mut first = live("solis", "1", "ZDF");
        first.header.chno = 11;
        let mut second = live("korath", "7", "ZDF");
        second.header.chno = 12;
        vec![group("News", vec![first, live("solis", "2", "ARD")]), group("Backup", vec![second])]
    };
    let config = FailoverGroupsConfig { keep_members: true, ..cfg() };
    let mut kept = playlist();
    let pending = group_playlist(&config, None, "T", &mut kept).groups;
    let mut hidden = playlist();
    let without = group_playlist(&cfg(), None, "T", &mut hidden).groups;

    let rows = |playlist: &[PlaylistGroup]| -> Vec<(String, Vec<ChannelRow>)> {
        playlist
            .iter()
            .map(|group| {
                let channels = group
                    .channels
                    .iter()
                    .map(|item| {
                        let header = &item.header;
                        (header.input_name.to_string(), header.chno, header.failover_group_uuid.is_some())
                    })
                    .collect();
                (group.title.to_string(), channels)
            })
            .collect()
    };
    assert_eq!(
        rows(&kept),
        [
            (
                "News".to_string(),
                vec![("solis".to_string(), 0, true), ("solis".to_string(), 0, false), ("solis".to_string(), 0, false)]
            ),
            ("Backup".to_string(), vec![("korath".to_string(), 12, false)]),
        ]
    );
    assert_eq!(rows(&hidden).len(), 1, "the emptied group is dropped without the option");

    let member_uuids = |groups: &[PendingFailoverGroup]| -> Vec<_> {
        groups[0].members.iter().map(|member| member.header.uuid).collect()
    };
    assert_eq!(member_uuids(&pending), member_uuids(&without), "the members of the group stay the same");
    let all: std::collections::HashSet<_> = kept
        .iter()
        .flat_map(|group| &group.channels)
        .map(|item| item.header.uuid)
        .chain(member_uuids(&pending))
        .collect();
    assert_eq!(all.len(), 6, "four rows and two members share no id");
}

#[test]
fn a_forced_group_with_the_number_of_a_kept_member_takes_it_away_from_the_member() {
    let mut first = live("solis", "1", "ZDF");
    first.header.failover_group = Some("zdf".into());
    let mut second = live("korath", "7", "ZDF");
    second.header.failover_group = Some("zdf".into());
    second.header.chno = 12;
    let mut playlist = vec![group("News", vec![first, second])];

    group_playlist(&FailoverGroupsConfig { keep_members: true, ..cfg() }, None, "T", &mut playlist);

    let numbers: Vec<_> =
        playlist[0].channels.iter().map(|c| (c.header.failover_group_uuid.is_some(), c.header.chno)).collect();
    assert_eq!(numbers, [(true, 12), (false, 0), (false, 0)]);
}

#[test]
fn kept_members_follow_a_group_channel_that_moves_and_keep_their_lock() {
    let mut overrides = overrides_with_manual("zdf", &[("solis", "1"), ("korath", "7")]);
    overrides.groups[0].playlist_group = Some("Best".into());
    let (first, second) = (live("solis", "1", "ZDF"), live("korath", "7", "ZDF 2"));
    let second_uuid = second.header.uuid;
    let mut playlist = vec![group("News", vec![first, second])];
    let config = FailoverGroupsConfig { keep_members: true, ..cfg() };

    let pending = group_playlist(&config, Some(&overrides), "T", &mut playlist).groups;

    let titles: Vec<(&str, usize)> = playlist.iter().map(|g| (g.title.as_ref(), g.channels.len())).collect();
    assert_eq!(titles, [("News", 2), ("Best", 1)]);

    let lock = std::sync::Arc::new(shared::model::ItemOverride::default());
    let mut locked = std::collections::HashMap::from([(second_uuid, lock)]);
    crate::processor::lock_group_representatives(&pending, &mut locked);
    assert!(locked.contains_key(&playlist[0].channels[1].header.uuid));
    assert!(!locked.contains_key(&playlist[0].channels[0].header.uuid));
}
