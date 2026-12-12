use super::*;

#[test]
fn cluster_is_the_single_source_of_truth_for_every_item_type() {
    use strum::IntoEnumIterator;

    for item_type in PlaylistItemType::iter() {
        let cluster = item_type.cluster();

        // `From` and the inherent method cannot disagree: one delegates.
        assert_eq!(XtreamCluster::from(item_type), cluster, "{item_type:?}");

        // is_cluster agrees with cluster() for the right one and rejects the
        // other two. This is what used to be a separately written match.
        assert!(item_type.is_cluster(cluster), "{item_type:?} should be in its own cluster");
        for other in [XtreamCluster::Live, XtreamCluster::Video, XtreamCluster::Series] {
            assert_eq!(item_type.is_cluster(other), other == cluster, "{item_type:?} vs {other:?}");
        }
    }
}

#[test]
fn is_series_info_matches_only_series_info_types() {
    use strum::IntoEnumIterator;

    for item_type in PlaylistItemType::iter() {
        let expected = matches!(item_type, PlaylistItemType::SeriesInfo | PlaylistItemType::LocalSeriesInfo);
        assert_eq!(item_type.is_series_info(), expected, "{item_type:?}");
    }
}

#[test]
fn from_stalker_uuid_is_seeded_with_input_name_not_category() {
    let mut item = StalkerPlaylistItem {
        stream_id: 42,
        category_name: Internable::intern("News".to_string()),
        ..StalkerPlaylistItem::default()
    };
    let converted_a = PlaylistItem::from_stalker(&item, "input_a");
    // A category rename must not change the identity of the channel.
    item.category_name = Internable::intern("World News".to_string());
    let converted_b = PlaylistItem::from_stalker(&item, "input_a");
    assert_eq!(converted_a.header.uuid, converted_b.header.uuid);
    // A different input owning the same stream id must produce a distinct identity.
    let converted_c = PlaylistItem::from_stalker(&item, "input_b");
    assert_ne!(converted_a.header.uuid, converted_c.header.uuid);
}

#[test]
fn xtream_playlist_item_conversion_falls_back_to_numeric_id_in_url() {
    let mut item = PlaylistItem {
        header: PlaylistItemHeader {
            id: "channel-alpha".intern(),
            url: "http://provider.example/live/user/pass/12345.ts".intern(),
            input_name: "input".intern(),
            item_type: PlaylistItemType::Live,
            xtream_cluster: XtreamCluster::Live,
            ..PlaylistItemHeader::default()
        },
    };
    item.header.freeze_input_stream_id();

    let xtream_item = XtreamPlaylistItem::from(&item);
    assert_eq!(xtream_item.provider_id, 12345);
}

#[test]
fn xtream_playlist_item_preserves_numeric_input_stream_id_as_string() {
    let mut item = PlaylistItem {
        header: PlaylistItemHeader {
            id: "80510".intern(),
            virtual_id: VirtualId::new(1001),
            url: "http://provider.example/live/user/pass/80510.ts".intern(),
            input_name: "input".intern(),
            item_type: PlaylistItemType::Live,
            xtream_cluster: XtreamCluster::Live,
            ..PlaylistItemHeader::default()
        },
    };
    item.header.freeze_input_stream_id();

    let xtream_item = XtreamPlaylistItem::from(&item);

    assert_eq!(xtream_item.provider_id, 80510);
    assert_eq!(xtream_item.input_stream_id.as_ref(), "80510");
    assert_eq!(xtream_item.get_input_stream_id().as_deref(), Some("80510"));
}

#[test]
fn alphanumeric_m3u_input_stream_id_survives_xtream_materialization() {
    let mut source = PlaylistItem {
        header: PlaylistItemHeader {
            id: "channel-alpha".intern(),
            url: "http://provider.example/live/user/pass/12345.ts".intern(),
            input_name: "input".intern(),
            item_type: PlaylistItemType::Live,
            xtream_cluster: XtreamCluster::Live,
            ..PlaylistItemHeader::default()
        },
    };
    source.header.freeze_input_stream_id();

    let m3u_item = M3uPlaylistItem::from(&source);
    let common_item = PlaylistItem::from(&m3u_item);
    let xtream_item = XtreamPlaylistItem::from(&common_item);

    assert_eq!(m3u_item.input_stream_id.as_ref(), "channel-alpha");
    assert_eq!(xtream_item.provider_id, 12345);
    assert_eq!(xtream_item.input_stream_id.as_ref(), "channel-alpha");
}

#[test]
fn url_hash_input_stream_id_is_preserved_verbatim() {
    let mut source = PlaylistItem {
        header: PlaylistItemHeader {
            id: "d34db33f".intern(),
            url: "http://provider.example/live/channel.m3u8".intern(),
            ..PlaylistItemHeader::default()
        },
    };
    source.header.freeze_input_stream_id();

    let m3u_item = M3uPlaylistItem::from(&source);

    assert_eq!(m3u_item.input_stream_id.as_ref(), "d34db33f");
}

#[test]
fn target_field_mapping_cannot_change_frozen_input_stream_id() {
    let mut header = PlaylistItemHeader { id: "origin-alpha".intern(), ..PlaylistItemHeader::default() };
    header.freeze_input_stream_id();

    assert!(header.set_field("id", "target-id"));

    assert_eq!(header.id.as_ref(), "target-id");
    assert_eq!(header.input_stream_id.as_ref(), "origin-alpha");
    assert!(!header.set_field("input_stream_id", "unexpected"));
    assert_eq!(header.input_stream_id.as_ref(), "origin-alpha");
}

#[test]
fn legacy_playlist_items_fall_back_to_provider_id_without_virtual_id() {
    let mut source = PlaylistItem {
        header: PlaylistItemHeader {
            id: "legacy-alpha".intern(),
            virtual_id: VirtualId::new(7001),
            url: "http://provider.example/live/user/pass/80510.ts".intern(),
            ..PlaylistItemHeader::default()
        },
    };
    source.header.freeze_input_stream_id();
    let mut m3u_item = M3uPlaylistItem::from(&source);
    m3u_item.input_stream_id = "".intern();
    let mut xtream_item = XtreamPlaylistItem::from(&source);
    xtream_item.input_stream_id = "".intern();

    assert_eq!(m3u_item.get_input_stream_id().as_deref(), Some("legacy-alpha"));
    assert_eq!(xtream_item.get_input_stream_id().as_deref(), Some("80510"));
    xtream_item.provider_id = 0;
    xtream_item.url = "http://provider.example/live/channel.ts".intern();
    assert_eq!(xtream_item.get_input_stream_id(), None);

    let mut legacy_common_item = PlaylistItem::from(&xtream_item);
    assert!(legacy_common_item.header.id.is_empty());
    assert_eq!(legacy_common_item.get_input_stream_id(), None);
    legacy_common_item.header.id = "target-mapped-id".intern();
    let rematerialized_m3u_item = M3uPlaylistItem::from(&legacy_common_item);
    let rematerialized_xtream_item = XtreamPlaylistItem::from(&legacy_common_item);
    assert_eq!(legacy_common_item.header.id.as_ref(), "target-mapped-id");
    assert_eq!(legacy_common_item.get_input_stream_id(), None);
    assert!(rematerialized_m3u_item.provider_id.is_empty());
    assert_eq!(rematerialized_m3u_item.get_input_stream_id(), None);
    assert_eq!(rematerialized_xtream_item.provider_id, 0);
    assert_eq!(rematerialized_xtream_item.get_input_stream_id(), None);

    xtream_item.input_stream_id = "explicit-origin-alpha".intern();
    assert_eq!(xtream_item.get_input_stream_id().as_deref(), Some("explicit-origin-alpha"));
    let identified_common_item = PlaylistItem::from(&xtream_item);
    assert_eq!(identified_common_item.header.input_stream_id.as_ref(), "explicit-origin-alpha");
    assert_eq!(identified_common_item.get_input_stream_id().as_deref(), Some("explicit-origin-alpha"));

    let identified_m3u_item = M3uPlaylistItem::from(&identified_common_item);
    let identified_xtream_item = XtreamPlaylistItem::from(&identified_common_item);
    assert_eq!(identified_m3u_item.input_stream_id.as_ref(), "explicit-origin-alpha");
    assert_eq!(identified_m3u_item.get_input_stream_id().as_deref(), Some("explicit-origin-alpha"));
    assert_eq!(identified_xtream_item.provider_id, 0);
    assert_eq!(identified_xtream_item.input_stream_id.as_ref(), "explicit-origin-alpha");
    assert_eq!(identified_xtream_item.get_input_stream_id().as_deref(), Some("explicit-origin-alpha"));
}

#[test]
fn failover_group_field_round_trips_through_dsl_setters() {
    use crate::model::{FieldGet, FieldSet, HeaderField, PlaylistItemHeader};
    let mut header = PlaylistItemHeader::default();
    assert_eq!(HeaderField::parse("failover_group"), Some(HeaderField::FailoverGroup));
    assert_eq!(HeaderField::FailoverGroup.as_str(), "failover_group");
    assert!(header.set(HeaderField::FailoverGroup, "ZDF"));
    assert_eq!(header.failover_group.as_deref(), Some("ZDF"));
    assert!(header.set(HeaderField::FailoverGroup, ""));
    assert_eq!(header.failover_group.as_deref(), Some(""));
    assert!(header.get(HeaderField::FailoverGroup).is_some());
}

#[test]
fn catchup_field_reads_zero_for_live_item_without_properties() {
    use crate::model::{FieldGet, FieldRef, HeaderField, PlaylistItemHeader, StreamProperties};

    let catchup_days = |header: &PlaylistItemHeader| match header.get(HeaderField::Catchup) {
        Some(FieldRef::Num(days)) => Some(days),
        _ => None,
    };

    let live_header = PlaylistItemHeader { item_type: PlaylistItemType::Live, ..Default::default() };
    assert_eq!(catchup_days(&live_header), Some(0));

    let video_header = PlaylistItemHeader { item_type: PlaylistItemType::Video, ..Default::default() };
    assert!(video_header.get(HeaderField::Catchup).is_none());

    let mut live =
        crate::model::LiveStreamProperties { tv_archive: Some(1), tv_archive_duration: Some(3), ..Default::default() };
    assert!(live.set_catchup_days(3));
    let with_props = PlaylistItemHeader {
        item_type: PlaylistItemType::Live,
        additional_properties: Some(StreamProperties::Live(Box::new(live))),
        ..Default::default()
    };
    assert_eq!(catchup_days(&with_props), Some(3));
}

#[test]
fn header_without_failover_group_field_still_deserializes() {
    let mut value = serde_json::to_value(crate::model::PlaylistItemHeader::default()).expect("serializes");
    value.as_object_mut().expect("object").remove("failover_group");
    let header: crate::model::PlaylistItemHeader = serde_json::from_value(value).expect("deserializes");
    assert!(header.failover_group.is_none());
}

#[test]
fn media_server_item_identity_survives_xtream_round_trip() {
    let media_server_item = |id: &str| {
        let mut item = PlaylistItem {
            header: PlaylistItemHeader {
                id: id.intern(),
                url: format!("media-server://jellyfin/server/item-{id}").intern(),
                input_name: "jellyfin".intern(),
                item_type: PlaylistItemType::Video,
                xtream_cluster: XtreamCluster::Video,
                ..PlaylistItemHeader::default()
            },
        };
        item.header.freeze_input_stream_id();
        item.header.gen_uuid();
        item
    };
    let first = media_server_item("media-server:server:lib:movie:aaaa");
    let second = media_server_item("media-server:server:lib:movie:bbbbbb");

    let first_back = PlaylistItem::from(&XtreamPlaylistItem::from(&first));
    let second_back = PlaylistItem::from(&XtreamPlaylistItem::from(&second));

    assert_eq!(first_back.header.id, first.header.id);
    assert_eq!(first_back.header.get_uuid(), first.header.get_uuid());
    assert_ne!(first_back.header.get_uuid(), second_back.header.get_uuid());
}

#[test]
fn media_server_item_with_numeric_url_keeps_stable_id_after_xtream_round_trip() {
    let mut item = PlaylistItem {
        header: PlaylistItemHeader {
            id: "media-server:server:lib:movie:14692".intern(),
            url: "media-server://plex/server/14692?part_key=%2Fparts%2F1".intern(),
            input_name: "plex".intern(),
            item_type: PlaylistItemType::Video,
            xtream_cluster: XtreamCluster::Video,
            ..PlaylistItemHeader::default()
        },
    };
    item.header.freeze_input_stream_id();
    item.header.gen_uuid();

    let xtream_item = XtreamPlaylistItem::from(&item);
    let back = PlaylistItem::from(&xtream_item);

    assert_eq!(xtream_item.provider_id, 14692);
    assert_eq!(xtream_item.get_uuid(), *item.header.get_uuid());
    assert_eq!(back.header.id, item.header.id);
    assert_eq!(back.header.get_uuid(), item.header.get_uuid());
}

#[test]
fn target_records_keep_input_url_empty_when_unchanged_and_round_trip() {
    let mut source = PlaylistItem {
        header: PlaylistItemHeader {
            id: "channel-1".intern(),
            url: "http://provider.example/live/ch1.ts".intern(),
            input_name: "input".intern(),
            item_type: PlaylistItemType::Live,
            xtream_cluster: XtreamCluster::Live,
            ..Default::default()
        },
    };
    source.header.freeze_input_url();
    assert_eq!(source.header.input_url.as_ref(), "http://provider.example/live/ch1.ts");

    // Unchanged URL: target records store empty input_url
    let xtream = XtreamPlaylistItem::from(&source);
    let m3u = M3uPlaylistItem::from(&source);
    assert_eq!(xtream.input_url.as_ref(), "");
    assert_eq!(m3u.input_url.as_ref(), "");
    assert_eq!(xtream.override_source_url().as_ref(), "http://provider.example/live/ch1.ts");
    assert_eq!(m3u.override_source_url().as_ref(), "http://provider.example/live/ch1.ts");

    // Rewritten URL: target records store input_url
    source.header.url = "http://mapped.example/live/rewritten.ts".intern();
    let xtream_mapped = XtreamPlaylistItem::from(&source);
    let m3u_mapped = M3uPlaylistItem::from(&source);
    assert_eq!(xtream_mapped.input_url.as_ref(), "http://provider.example/live/ch1.ts");
    assert_eq!(m3u_mapped.input_url.as_ref(), "http://provider.example/live/ch1.ts");
    assert_eq!(xtream_mapped.override_source_url().as_ref(), "http://provider.example/live/ch1.ts");
    assert_eq!(m3u_mapped.override_source_url().as_ref(), "http://provider.example/live/ch1.ts");

    // Round trip back to PlaylistItem preserves input_url
    let from_xtream = PlaylistItem::from(&xtream_mapped);
    let from_m3u = PlaylistItem::from(&m3u_mapped);
    assert_eq!(from_xtream.header.input_url.as_ref(), "http://provider.example/live/ch1.ts");
    assert_eq!(from_m3u.header.input_url.as_ref(), "http://provider.example/live/ch1.ts");
    assert_eq!(from_xtream.header.url.as_ref(), "http://mapped.example/live/rewritten.ts");
    assert_eq!(from_m3u.header.url.as_ref(), "http://mapped.example/live/rewritten.ts");
}
