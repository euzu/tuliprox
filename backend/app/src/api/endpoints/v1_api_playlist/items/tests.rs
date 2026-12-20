use super::{
    cluster_name, collect_page, collect_page_tracked, drain_records, effective_hidden, field_value, finish_target_page,
    hidden_fingerprint, hidden_overlay_items_with_opener, hidden_overlay_rows_with_opener, hidden_parents,
    merge_hidden_items, parse_cluster, production_hidden_opener, project, read_revisions_match, read_stored,
    resolve_hidden_rows, run_items_query, sanitized_additional_properties, skipped_records_note, summarize_input,
    visible_in_target_listing, CollectedHidden, EpgLookup, EpgStatus, HiddenGroup, HiddenOverlayKey, HiddenWanted,
    ItemField, ItemFilter, ItemPage, ItemRow, ItemSearchField, ItemsQuery, ItemsResponse, SourceName,
    StoredPlaylistRecord, ValidatedItemsQuery, DEFAULT_ITEM_FIELDS, DEFAULT_SEARCH_FIELDS, NO_STORED_PLAYLIST_NOTE,
};
use crate::{
    api::{
        endpoints::v1_api_playlist::inspect_common::{CaseInsensitiveNeedle, PageWindow},
        model::{create_test_app_state, AppState},
    },
    model::{Config, ConfigInput, ConfigSource, ConfigTarget, M3uTargetOutput, SourcesConfig, TargetOutput},
    repository::{LockedReceiverStream, OverridePatchItem, OverrideScope},
    utils::{canonicalize_untrusted_epg_id, EpgIdOutputCase},
};
use arc_swap::ArcSwapOption;
use shared::{
    error::TuliproxError,
    foundation::Filter,
    model::{
        CatchupAttribute, CatchupProperties, ConfigPaths, ConfigTargetOptions, EpisodeStreamProperties, FieldDelta,
        InputType, ItemOverride, ItemOverridePatch, LiveStreamProperties, M3uPlaylistItem, OverrideFieldOp,
        OverrideItemKind, PlaylistItem, PlaylistItemHeader, PlaylistItemType, ProcessingOrder,
        SeriesStreamDetailEpisodeProperties, SeriesStreamDetailProperties, SeriesStreamProperties, StreamProperties,
        UUIDType, VideoStreamDetailProperties, VideoStreamProperties, VirtualId, XtreamCluster, XtreamPlaylistItem,
    },
    utils::{extract_id_from_url, Internable},
};
use std::{
    collections::HashSet,
    ops::ControlFlow,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
};
use tuliprox_core::model::InputAliasMap;

/// A provider URL as stored on records: the credentials sit in the path.
pub(in crate::api::endpoints::v1_api_playlist) const SECRET_URL: &str =
    "http://provider.example:8080/live/secret-user/secret-pass/42.ts";

pub(in crate::api::endpoints::v1_api_playlist) fn m3u_item(
    virtual_id: u32,
    provider_id: &str,
    name: &str,
    group: &str,
    epg: Option<&str>,
) -> M3uPlaylistItem {
    M3uPlaylistItem {
        virtual_id: VirtualId::new(virtual_id),
        provider_id: provider_id.intern(),
        name: name.intern(),
        chno: 3,
        logo: "http://logo.example/a.png".intern(),
        logo_small: "".intern(),
        group: group.intern(),
        title: name.intern(),
        parent_code: "".intern(),
        audio_track: "".intern(),
        time_shift: "".intern(),
        rec: "".intern(),
        url: SECRET_URL.intern(),
        epg_channel_id: epg.map(Internable::intern),
        input_name: "input-a".intern(),
        item_type: PlaylistItemType::Live,
        t_stream_url: SECRET_URL.intern(),
        t_resource_url: None,
        t_catchup_source: None,
        t_catchup_mode: None,
        source_ordinal: 7,
        additional_properties: None,
        input_stream_id: provider_id.intern(),
        upstream_user_agent: None,
        input_url: "".intern(),
    }
}

pub(in crate::api::endpoints::v1_api_playlist) fn xtream_item(
    virtual_id: u32,
    provider_id: u32,
    name: &str,
    group: &str,
    epg: Option<&str>,
) -> XtreamPlaylistItem {
    XtreamPlaylistItem {
        virtual_id: VirtualId::new(virtual_id),
        provider_id,
        name: name.intern(),
        logo: "http://logo.example/a.png".intern(),
        logo_small: "".intern(),
        group: group.intern(),
        title: name.intern(),
        parent_code: "".intern(),
        rec: "".intern(),
        url: SECRET_URL.intern(),
        epg_channel_id: epg.map(Internable::intern),
        xtream_cluster: XtreamCluster::Live,
        additional_properties: None,
        item_type: PlaylistItemType::Live,
        category_id: 9,
        input_name: "input-a".intern(),
        channel_no: 3,
        source_ordinal: 7,
        input_stream_id: provider_id.to_string().intern(),
        upstream_user_agent: None,
        input_url: "".intern(),
    }
}

fn no_filter<'a>() -> ItemFilter<'a> {
    ItemFilter {
        needle: None,
        search_fields: DEFAULT_SEARCH_FIELDS,
        group: None,
        epg: None,
        epg_status: &[],
        aliases: None,
    }
}

fn lookup(keys: &[&str], case: EpgIdOutputCase) -> EpgLookup {
    EpgLookup::new(Arc::new(keys.iter().map(|key| Arc::<str>::from(*key)).collect()), case)
}

/// A finished record stream: the channel is pre-filled and its sender dropped, so the stream ends after `entries`.
/// `skipped` presets the skip counter the real reader increments for unreadable records.
pub(in crate::api::endpoints::v1_api_playlist) fn stream_with_skips<R>(
    entries: Vec<Result<R, TuliproxError>>,
    skipped: usize,
) -> LockedReceiverStream<Result<R, TuliproxError>> {
    let (tx, rx) = tokio::sync::mpsc::channel(entries.len().max(1));
    for entry in entries {
        assert!(tx.try_send(entry).is_ok(), "the channel holds every entry");
    }
    drop(tx);
    LockedReceiverStream::new_empty(rx).with_skip_counter(Arc::new(AtomicUsize::new(skipped)))
}

fn stream_of<R>(records: Vec<R>) -> LockedReceiverStream<Result<R, TuliproxError>> {
    stream_with_skips(records.into_iter().map(Ok).collect(), 0)
}

/// The row as the JSON object a client receives.
fn row_json(row: &ItemRow) -> serde_json::Value { serde_json::to_value(row).expect("a row serializes") }

fn names(page: &super::ItemPage) -> Vec<String> {
    page.items.iter().map(|item| row_json(item)["name"].as_str().unwrap_or_default().to_string()).collect()
}

fn playlist() -> Vec<M3uPlaylistItem> {
    vec![
        m3u_item(1, "p1", "BBC One", "UK", Some("bbc.one")),
        m3u_item(2, "p2", "BBC Two", "UK", Some("bbc.two")),
        m3u_item(3, "p3", "CNN News", "US", None),
        m3u_item(4, "p4", "Sky Sports", "UK", Some("sky.sports")),
        m3u_item(5, "p5", "Arte", "DE", Some("arte.de")),
    ]
}

#[test]
fn filter_search_is_case_insensitive_over_the_default_fields() {
    let needle = CaseInsensitiveNeedle::new(Some("bBc"));
    let filter = ItemFilter { needle: needle.as_ref(), ..no_filter() };
    let matched: Vec<_> = playlist().into_iter().filter(|item| filter.matches(item)).map(|i| i.name).collect();
    assert_eq!(matched.len(), 2);

    let by_group = CaseInsensitiveNeedle::new(Some("us"));
    let filter = ItemFilter { needle: by_group.as_ref(), ..no_filter() };
    let matched: Vec<_> = playlist().into_iter().filter(|item| filter.matches(item)).map(|i| i.name).collect();
    assert_eq!(matched, vec!["CNN News".intern()], "group is a default search field");
}

#[test]
fn filter_search_field_restricts_the_search() {
    let needle = CaseInsensitiveNeedle::new(Some("sky"));
    let by_epg_id = [ItemSearchField::EpgChannelId];
    let filter = ItemFilter { needle: needle.as_ref(), search_fields: &by_epg_id, ..no_filter() };
    assert_eq!(playlist().iter().filter(|item| filter.matches(*item)).count(), 1);

    let by_name_only = [ItemSearchField::Name];
    let needle = CaseInsensitiveNeedle::new(Some("uk"));
    let filter = ItemFilter { needle: needle.as_ref(), search_fields: &by_name_only, ..no_filter() };
    assert_eq!(playlist().iter().filter(|item| filter.matches(*item)).count(), 0, "group text is not searched");
}

#[test]
fn filter_group_is_exact_and_combines_with_search_by_and() {
    let filter = ItemFilter { group: Some("UK"), ..no_filter() };
    assert_eq!(playlist().iter().filter(|item| filter.matches(*item)).count(), 3);
    let filter = ItemFilter { group: Some("uk"), ..no_filter() };
    assert_eq!(playlist().iter().filter(|item| filter.matches(*item)).count(), 0, "exact match is case-sensitive");

    let needle = CaseInsensitiveNeedle::new(Some("sports"));
    let filter = ItemFilter { group: Some("UK"), needle: needle.as_ref(), ..no_filter() };
    let matched: Vec<_> = playlist().into_iter().filter(|item| filter.matches(item)).map(|i| i.name).collect();
    assert_eq!(matched, vec!["Sky Sports".intern()]);
    let filter = ItemFilter { group: Some("US"), needle: needle.as_ref(), ..no_filter() };
    assert_eq!(playlist().iter().filter(|item| filter.matches(*item)).count(), 0);
}

#[test]
fn filter_without_search_text_matches_everything() {
    assert!(CaseInsensitiveNeedle::new(Some("")).is_none());
    let filter = no_filter();
    assert_eq!(playlist().iter().filter(|item| filter.matches(*item)).count(), 5);
}

#[test]
fn epg_status_classification_and_filter() {
    let lookup = lookup(&["bbc.one", "arte.de"], EpgIdOutputCase::Preserve);
    assert_eq!(lookup.classify(None), EpgStatus::MissingId);
    assert_eq!(lookup.classify(Some("  ")), EpgStatus::MissingId);
    assert_eq!(lookup.classify(Some("bbc.one")), EpgStatus::Matched);
    assert_eq!(lookup.classify(Some("bbc.two")), EpgStatus::Unmatched);
    assert_eq!(lookup.classify(Some("BBC.One")), EpgStatus::Unmatched, "case is preserved for this target");

    let wanted = [EpgStatus::Unmatched, EpgStatus::MissingId];
    let filter = ItemFilter { epg: Some(&lookup), epg_status: &wanted, ..no_filter() };
    let matched: Vec<_> = playlist().into_iter().filter(|item| filter.matches(item)).map(|i| i.name).collect();
    assert_eq!(matched, vec!["BBC Two".intern(), "CNN News".intern(), "Sky Sports".intern()]);
}

#[test]
fn epg_status_canonicalization_matches_the_xmltv_output_casing() {
    let keys = ["bbc.one", "sky.sports"];
    let folded = lookup(&keys, EpgIdOutputCase::LowercaseAscii);
    for id in ["BBC.One", "bbc.one", "Sky.SPORTS", "other"] {
        let canonical = canonicalize_untrusted_epg_id(id, EpgIdOutputCase::LowercaseAscii);
        let expected = if keys.contains(&canonical.as_ref()) { EpgStatus::Matched } else { EpgStatus::Unmatched };
        assert_eq!(folded.classify(Some(id)), expected, "{id}");
    }
    let preserved = lookup(&["BBC.One"], EpgIdOutputCase::Preserve);
    assert_eq!(preserved.classify(Some("BBC.One")), EpgStatus::Matched);
    assert_eq!(preserved.classify(Some("bbc.one")), EpgStatus::Unmatched);
}

#[tokio::test]
async fn collect_page_counts_all_matches_and_keeps_only_the_window() {
    let window = PageWindow::resolve(Some(1), Some(2), 50, 500);
    let page = collect_page(stream_of(playlist()), |_| true, &no_filter(), &[ItemField::Name], window).await.unwrap();
    assert_eq!(page.total_matched, 5);
    assert_eq!(names(&page), vec!["BBC Two", "CNN News"]);
    assert!(window.has_more(page.total_matched, page.items.len()));

    let last = PageWindow::resolve(Some(3), Some(10), 50, 500);
    let page = collect_page(stream_of(playlist()), |_| true, &no_filter(), &[ItemField::Name], last).await.unwrap();
    assert_eq!(names(&page), vec!["Sky Sports", "Arte"]);
    assert!(!last.has_more(page.total_matched, page.items.len()));

    let beyond = PageWindow::resolve(Some(50), Some(10), 50, 500);
    let page = collect_page(stream_of(playlist()), |_| true, &no_filter(), &[ItemField::Name], beyond).await.unwrap();
    assert_eq!((page.total_matched, page.items.len()), (5, 0));
    assert!(!beyond.has_more(page.total_matched, page.items.len()));
}

#[tokio::test]
async fn collect_page_total_counts_only_filtered_records() {
    let needle = CaseInsensitiveNeedle::new(Some("bbc"));
    let filter = ItemFilter { needle: needle.as_ref(), ..no_filter() };
    let window = PageWindow::resolve(None, Some(1), 50, 500);
    let page = collect_page(stream_of(playlist()), |_| true, &filter, &[ItemField::Name], window).await.unwrap();
    assert_eq!(page.total_matched, 2);
    assert_eq!(names(&page), vec!["BBC One"]);
    assert!(window.has_more(page.total_matched, page.items.len()));
}

#[tokio::test]
async fn collect_page_aborts_on_a_stream_error_instead_of_returning_a_partial_page() {
    let records: Vec<Result<M3uPlaylistItem, TuliproxError>> = vec![
        Ok(m3u_item(1, "p1", "A", "g", None)),
        Err(TuliproxError::RepositoryM3u("boom".to_string())),
        Ok(m3u_item(2, "p2", "B", "g", None)),
    ];
    let window = PageWindow::resolve(None, None, 50, 500);
    let result = collect_page(stream_with_skips(records, 0), |_| true, &no_filter(), &[ItemField::Name], window).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn collect_page_reports_the_records_the_reader_skipped() {
    let window = PageWindow::resolve(None, Some(2), 50, 500);
    let page = collect_page(
        stream_with_skips::<M3uPlaylistItem>(vec![], 0),
        |_| true,
        &no_filter(),
        &[ItemField::Name],
        window,
    )
    .await
    .unwrap();
    assert_eq!(page.skipped_records, 0, "a healthy stream skips nothing");

    let entries = playlist().into_iter().map(Ok).collect();
    let page =
        collect_page(stream_with_skips(entries, 2), |_| true, &no_filter(), &[ItemField::Name], window).await.unwrap();
    assert_eq!((page.total_matched, page.skipped_records), (5, 2), "skipped records are not part of the total");

    let page = collect_page(stream_with_skips::<M3uPlaylistItem>(vec![], 3), |_| true, &no_filter(), &[], window)
        .await
        .unwrap();
    assert_eq!((page.total_matched, page.items.len(), page.skipped_records), (0, 0, 3));
}

#[tokio::test]
async fn collect_page_reads_the_skip_count_after_the_stream_is_drained() {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let counter = Arc::new(AtomicUsize::new(0));
    let stream = LockedReceiverStream::new_empty(rx).with_skip_counter(Arc::clone(&counter));
    let producer = tokio::spawn(async move {
        assert!(tx.send(Ok(m3u_item(1, "p1", "A", "g", None))).await.is_ok());
        counter.fetch_add(1, Ordering::Release);
        assert!(tx.send(Ok(m3u_item(2, "p2", "B", "g", None))).await.is_ok());
        counter.fetch_add(1, Ordering::Release);
    });
    let window = PageWindow::resolve(None, None, 50, 500);
    let page = collect_page(stream, |_| true, &no_filter(), &[ItemField::Name], window).await.unwrap();
    producer.await.unwrap();
    assert_eq!((page.total_matched, page.skipped_records), (2, 2));
}

fn response_json(page: Option<super::ItemPage>) -> serde_json::Value {
    let query = ValidatedItemsQuery::parse(ItemsQuery {
        target: Some("t".to_string()),
        cluster: Some("live".to_string()),
        ..ItemsQuery::default()
    })
    .expect("a target alone is a valid query");
    serde_json::to_value(ItemsResponse::new("target", "t", &query, page)).expect("the response serializes")
}

#[test]
fn items_response_always_carries_skipped_records_and_notes_only_incomplete_listings() {
    let page = |skipped_records| super::ItemPage {
        total_matched: 1,
        skipped_records,
        items: Vec::new(),
        matched_keys: HashSet::new(),
    };

    let healthy = response_json(Some(page(0)));
    assert_eq!(healthy["skipped_records"], 0);
    assert!(healthy.get("note").is_none(), "a healthy page has no note");

    let damaged = response_json(Some(page(4)));
    assert_eq!(damaged["skipped_records"], 4);
    assert_eq!(damaged["total_matched"], 1);
    assert_eq!(damaged["note"], skipped_records_note(4).as_str());
    assert_eq!(
        damaged["note"],
        "4 stored record(s) could not be read and are missing from this listing; total_matched does not include \
         them (see the server log)."
    );

    let no_database = response_json(None);
    assert_eq!(no_database["skipped_records"], 0);
    assert_eq!(no_database["total_matched"], 0);
    assert_eq!(no_database["note"], NO_STORED_PLAYLIST_NOTE);
}

#[test]
fn series_cluster_of_a_target_hides_episode_rows_like_the_web_ui_listing() {
    let mut episode = xtream_item(1, 1, "S01E01", "Shows", None);
    episode.item_type = PlaylistItemType::Series;
    let mut info = xtream_item(2, 2, "Show", "Shows", None);
    info.item_type = PlaylistItemType::SeriesInfo;
    let mut local_episode = m3u_item(3, "3", "Local", "Shows", None);
    local_episode.item_type = PlaylistItemType::LocalSeries;

    for cluster in [XtreamCluster::Live, XtreamCluster::Video] {
        assert!(visible_in_target_listing(cluster, &episode), "only the series cluster hides rows");
    }
    // Same predicate as `get_playlist_for_target`: `!item_type.is_series()` for the series cluster.
    for record_type in [
        PlaylistItemType::Series,
        PlaylistItemType::SeriesInfo,
        PlaylistItemType::LocalSeries,
        PlaylistItemType::LocalSeriesInfo,
        PlaylistItemType::Live,
        PlaylistItemType::Video,
    ] {
        let mut item = xtream_item(9, 9, "x", "g", None);
        item.item_type = record_type;
        assert_eq!(visible_in_target_listing(XtreamCluster::Series, &item), !record_type.is_series());
    }
    assert!(!visible_in_target_listing(XtreamCluster::Series, &episode));
    assert!(visible_in_target_listing(XtreamCluster::Series, &info));
    assert!(!visible_in_target_listing(XtreamCluster::Series, &local_episode));
}

#[test]
fn default_projection_is_compact_and_ordered() {
    let item = xtream_item(11, 22, "Name", "Group", Some("epg.id"));
    let projected = row_json(&project(&item, DEFAULT_ITEM_FIELDS, None, None));
    let keys: Vec<&str> = projected.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "virtual_id",
            "provider_id",
            "name",
            "title",
            "group",
            "item_type",
            "cluster",
            "epg_channel_id",
            "category_id",
            "channel_no"
        ]
    );
    assert_eq!(projected["virtual_id"], 11);
    assert_eq!(projected["provider_id"], "22");
    assert_eq!(projected["item_type"], "live");
    assert_eq!(projected["cluster"], "live");
    assert_eq!(projected["category_id"], 9);
    assert_eq!(projected["epg_channel_id"], "epg.id");
}

#[test]
fn projection_honors_requested_fields_and_order() {
    let item = xtream_item(11, 22, "Name", "Group", None);
    let projected =
        row_json(&project(&item, &[ItemField::SourceOrdinal, ItemField::InputName, ItemField::Logo], None, None));
    let keys: Vec<&str> = projected.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["source_ordinal", "input_name", "logo"]);
    assert_eq!(projected["source_ordinal"], 7);
    assert_eq!(projected["input_name"], "input-a");
    assert_eq!(projected["logo"], "http://logo.example/a.png");
    assert!(projected.get("epg_channel_id").is_none(), "unrequested field is absent");
}

#[test]
fn opt_in_fields_are_not_in_the_default_set() {
    for opt_in in [
        ItemField::Logo,
        ItemField::LogoSmall,
        ItemField::ParentCode,
        ItemField::Rec,
        ItemField::InputName,
        ItemField::InputStreamId,
        ItemField::SourceOrdinal,
        ItemField::AdditionalProperties,
        ItemField::EpgStatus,
    ] {
        assert!(!DEFAULT_ITEM_FIELDS.contains(&opt_in), "{}", opt_in.name());
    }
}

#[test]
fn epg_status_field_is_null_without_a_lookup_and_classified_with_one() {
    let item = xtream_item(1, 1, "n", "g", Some("known"));
    assert_eq!(field_value(&item, ItemField::EpgStatus, None, None), serde_json::Value::Null);
    let lookup = lookup(&["known"], EpgIdOutputCase::Preserve);
    assert_eq!(field_value(&item, ItemField::EpgStatus, Some(&lookup), None), "matched");
}

#[test]
fn url_is_never_returned_for_any_field_or_item_type() {
    let mut with_props = xtream_item(1, 2, "n", "g", Some("e"));
    with_props.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
        direct_source: SECRET_URL.intern(),
        stream_icon: "http://img.example/i.png".intern(),
        ..LiveStreamProperties::default()
    })));
    let mut m3u = m3u_item(1, "p", "n", "g", Some("e"));
    m3u.additional_properties = with_props.additional_properties.clone();

    assert!(!ItemField::NAMES.contains(&"url"));
    for projected in [project(&with_props, ItemField::ALL, None, None), project(&m3u, ItemField::ALL, None, None)] {
        assert!(row_json(&projected).get("url").is_none());
        let json = serde_json::to_string(&projected).unwrap();
        assert!(!json.contains("secret-user"), "{json}");
        assert!(!json.contains("secret-pass"), "{json}");
        assert!(!json.contains("provider.example"), "{json}");
    }
}

#[test]
fn logo_with_credentials_is_not_returned() {
    let mut item = m3u_item(1, "p", "n", "g", None);
    item.logo = "http://user:pw@cdn.example/logo.png".intern();
    item.logo_small = "http://cdn.example/l.png?username=a&password=b".intern();
    assert_eq!(field_value(&item, ItemField::Logo, None, None), serde_json::Value::Null);
    assert_eq!(field_value(&item, ItemField::LogoSmall, None, None), serde_json::Value::Null);
}

#[test]
fn sanitizer_drops_url_and_credential_members_of_live_properties() {
    let properties = StreamProperties::Live(Box::new(LiveStreamProperties {
        name: "Chan".intern(),
        category_id: 5,
        stream_id: 77,
        stream_icon: "http://img.example/i.png".intern(),
        direct_source: SECRET_URL.intern(),
        video: Some("probe-video".intern()),
        audio: Some("probe-audio".intern()),
        bitrate: 1234,
        catchup: Some(CatchupProperties {
            mode: Some("append".intern()),
            days: Some("3".intern()),
            source: Some("http://provider.example/catchup/{utc}?token=catchup-token".intern()),
            extra_attributes: vec![CatchupAttribute { name: "k".intern(), value: "extra-secret".intern() }],
            ..CatchupProperties::default()
        }),
        ..LiveStreamProperties::default()
    }));
    let value = sanitized_additional_properties(&properties);
    let live = &value["Live"];
    assert_eq!(live["name"], "Chan");
    assert_eq!(live["category_id"], 5);
    assert_eq!(live["stream_id"], 77);
    assert_eq!(live["bitrate"], 1234);
    assert_eq!(live["stream_icon"], "http://img.example/i.png");
    assert_eq!(live["catchup"]["mode"], "append");
    assert_eq!(live["catchup"]["days"], "3");
    for dropped in ["direct_source", "video", "audio"] {
        assert!(live.get(dropped).is_none(), "{dropped}");
    }
    for dropped in ["source", "extra_attributes"] {
        assert!(live["catchup"].get(dropped).is_none(), "catchup.{dropped}");
    }
    let json = value.to_string();
    for secret in ["secret-user", "secret-pass", "catchup-token", "extra-secret", "probe-video"] {
        assert!(!json.contains(secret), "{secret} leaked in {json}");
    }
}

#[test]
fn sanitizer_drops_url_members_of_video_series_and_episode_properties() {
    let video = StreamProperties::Video(Box::new(VideoStreamProperties {
        name: "Movie".intern(),
        direct_source: SECRET_URL.intern(),
        container_extension: "mkv".intern(),
        trailer: Some("yt-id".intern()),
        details: Some(VideoStreamDetailProperties {
            kinopoisk_url: Some("https://kinopoisk.example/film/1".intern()),
            genre: Some("Drama".intern()),
            video: Some("probe".intern()),
            ..VideoStreamDetailProperties::default()
        }),
        ..VideoStreamProperties::default()
    }));
    let value = sanitized_additional_properties(&video);
    assert_eq!(value["Video"]["name"], "Movie");
    assert_eq!(value["Video"]["container_extension"], "mkv");
    assert_eq!(value["Video"]["trailer"], "yt-id");
    assert_eq!(value["Video"]["details"]["genre"], "Drama");
    assert!(value["Video"].get("direct_source").is_none());
    assert!(value["Video"]["details"].get("kinopoisk_url").is_none());
    assert!(value["Video"]["details"].get("video").is_none());

    let series = StreamProperties::Series(Box::new(SeriesStreamProperties {
        name: "Show".intern(),
        details: Some(SeriesStreamDetailProperties::new(
            None,
            Vec::new(),
            Some(vec![SeriesStreamDetailEpisodeProperties {
                title: "Pilot".intern(),
                direct_source: SECRET_URL.intern(),
                video: Some("probe".intern()),
                ..SeriesStreamDetailEpisodeProperties::default()
            }]),
        )),
        ..SeriesStreamProperties::default()
    }));
    let value = sanitized_additional_properties(&series);
    let episode = &value["Series"]["details"]["episodes"][0];
    assert_eq!(episode["title"], "Pilot");
    assert!(episode.get("direct_source").is_none());
    assert!(episode.get("video").is_none());
    assert!(!value.to_string().contains("secret-pass"));

    let episode_props = StreamProperties::Episode(Box::new(EpisodeStreamProperties {
        episode_id: 4,
        episode: 2,
        season: 1,
        added: None,
        release_date: None,
        series_release_date: None,
        plot: None,
        tmdb: None,
        movie_image: "http://img.example/e.png".intern(),
        container_extension: "mp4".intern(),
        video: Some("probe".intern()),
        audio: None,
    }));
    let value = sanitized_additional_properties(&episode_props);
    assert_eq!(value["Episode"]["episode_id"], 4);
    assert!(value["Episode"].get("video").is_none());
}

#[test]
fn sanitizer_drops_credential_bearing_string_values_under_unknown_keys() {
    let mut value = serde_json::json!({
        "ok": "plain text",
        "link": "http://user:pw@host/x",
        "query": "http://host/x?password=1",
        "extra_url": "http://host/ok",
        "list": ["fine", "https://a:b@host/"],
        "nested": { "direct_source": "x", "keep": 1 },
    });
    super::sanitize_json(&mut value);
    assert_eq!(value, serde_json::json!({ "ok": "plain text", "list": ["fine"], "nested": { "keep": 1 } }));
}

#[test]
fn xtream_and_m3u_records_normalize_to_the_same_projection() {
    let xtream = xtream_item(5, 42, "Arte", "DE", Some("arte.de"));
    let mut m3u = m3u_item(5, "42", "Arte", "DE", Some("arte.de"));
    m3u.input_stream_id = "42".intern();
    let shared_fields = [
        ItemField::VirtualId,
        ItemField::ProviderId,
        ItemField::Name,
        ItemField::Title,
        ItemField::Group,
        ItemField::ItemType,
        ItemField::Cluster,
        ItemField::EpgChannelId,
        ItemField::ChannelNo,
        ItemField::Logo,
        ItemField::LogoSmall,
        ItemField::ParentCode,
        ItemField::Rec,
        ItemField::InputName,
        ItemField::InputStreamId,
        ItemField::SourceOrdinal,
        ItemField::AdditionalProperties,
    ];
    assert_eq!(project(&xtream, &shared_fields, None, None), project(&m3u, &shared_fields, None, None));
    // M3U records have no category id.
    assert_eq!(field_value(&xtream, ItemField::CategoryId, None, None), 9);
    assert_eq!(field_value(&m3u, ItemField::CategoryId, None, None), serde_json::Value::Null);
}

#[test]
fn m3u_cluster_is_derived_from_the_item_type() {
    let mut item = m3u_item(1, "1", "n", "g", None);
    for (item_type, cluster) in [
        (PlaylistItemType::LiveHls, "live"),
        (PlaylistItemType::Video, "video"),
        (PlaylistItemType::Catchup, "video"),
        (PlaylistItemType::SeriesInfo, "series"),
    ] {
        item.item_type = item_type;
        assert_eq!(field_value(&item, ItemField::Cluster, None, None), cluster);
        assert_eq!(cluster_name(item.cluster()), cluster);
    }
}

#[test]
fn field_and_search_field_lists_are_consistent() {
    assert_eq!(ItemField::ALL.len(), ItemField::NAMES.len());
    assert_eq!(ItemSearchField::ALL.len(), ItemSearchField::NAMES.len());
    let unique: HashSet<_> = ItemField::NAMES.iter().collect();
    assert_eq!(unique.len(), ItemField::NAMES.len());
    for field in DEFAULT_ITEM_FIELDS {
        assert!(ItemField::ALL.contains(field));
    }
    for field in DEFAULT_SEARCH_FIELDS {
        assert!(ItemSearchField::ALL.contains(field));
    }
    assert_eq!(EpgStatus::NAMES, &["missing_id", "unmatched", "matched"]);
}

fn target_query() -> ItemsQuery {
    ItemsQuery { target: Some("t".to_string()), cluster: Some("live".to_string()), ..ItemsQuery::default() }
}

#[test]
fn query_requires_exactly_one_of_target_and_input() {
    let neither = ValidatedItemsQuery::parse(ItemsQuery { cluster: Some("live".into()), ..ItemsQuery::default() });
    assert!(neither.unwrap_err().message().contains("Exactly one"));
    let both = ValidatedItemsQuery::parse(ItemsQuery { input: Some("i".to_string()), ..target_query() });
    assert!(both.unwrap_err().message().contains("not both"));
    let blank = ValidatedItemsQuery::parse(ItemsQuery { target: Some("  ".to_string()), ..target_query() });
    assert!(blank.is_err(), "a blank name counts as absent");
    assert!(matches!(ValidatedItemsQuery::parse(target_query()).unwrap().source, SourceName::Target(_)));
}

#[test]
fn query_rejects_unknown_enum_values_and_lists_the_allowed_ones() {
    let err =
        ValidatedItemsQuery::parse(ItemsQuery { cluster: Some("vod".to_string()), ..target_query() }).unwrap_err();
    assert!(err.message().contains("live, video, series"), "{}", err.message());
    let err = ValidatedItemsQuery::parse(ItemsQuery { cluster: None, ..target_query() }).unwrap_err();
    assert!(err.message().contains("Missing cluster"), "{}", err.message());

    let err =
        ValidatedItemsQuery::parse(ItemsQuery { fields: Some(vec!["url".to_string()]), ..target_query() }).unwrap_err();
    assert!(err.message().contains("Unknown fields 'url'"), "{}", err.message());
    assert!(err.message().contains(&ItemField::NAMES.join(", ")), "{}", err.message());

    let err =
        ValidatedItemsQuery::parse(ItemsQuery { search_field: Some(vec!["bogus".to_string()]), ..target_query() })
            .unwrap_err();
    assert!(err.message().contains(&ItemSearchField::NAMES.join(", ")), "{}", err.message());

    let err = ValidatedItemsQuery::parse(ItemsQuery { epg_status: Some(vec!["x".to_string()]), ..target_query() })
        .unwrap_err();
    assert!(err.message().contains("missing_id, unmatched, matched"), "{}", err.message());
}

#[test]
fn query_applies_defaults_and_paging_limits() {
    let query = ValidatedItemsQuery::parse(target_query()).unwrap();
    assert_eq!(query.fields, DEFAULT_ITEM_FIELDS);
    assert_eq!(query.search_fields, DEFAULT_SEARCH_FIELDS);
    assert_eq!((query.window.offset, query.window.limit, query.window.limit_clamped), (0, 50, false));
    assert!(!query.wants_epg());

    let query = ValidatedItemsQuery::parse(ItemsQuery {
        limit: Some(100_000),
        offset: Some(10),
        fields: Some(vec!["name".to_string(), "epg_status".to_string()]),
        ..target_query()
    })
    .unwrap();
    assert_eq!((query.window.offset, query.window.limit, query.window.limit_clamped), (10, 500, true));
    assert!(query.wants_epg(), "epg_status field needs the EPG lookup");
}

#[test]
fn epg_status_on_an_input_is_rejected() {
    let input = |extra: ItemsQuery| ItemsQuery {
        target: None,
        input: Some("i".to_string()),
        cluster: Some("live".to_string()),
        ..extra
    };
    let by_filter = ValidatedItemsQuery::parse(input(ItemsQuery {
        epg_status: Some(vec!["matched".to_string()]),
        ..ItemsQuery::default()
    }));
    assert!(by_filter.unwrap_err().message().contains("only available for a target"));
    let by_field = ValidatedItemsQuery::parse(input(ItemsQuery {
        fields: Some(vec!["epg_status".to_string()]),
        ..ItemsQuery::default()
    }));
    assert!(by_field.is_err());
    assert!(ValidatedItemsQuery::parse(input(ItemsQuery::default())).is_ok());
}

#[test]
fn cluster_param_parsing() {
    assert_eq!(parse_cluster(Some("live")).unwrap(), XtreamCluster::Live);
    assert_eq!(parse_cluster(Some(" video ")).unwrap(), XtreamCluster::Video);
    assert_eq!(parse_cluster(Some("series")).unwrap(), XtreamCluster::Series);
    assert!(parse_cluster(Some("movie")).is_err());
    assert!(parse_cluster(Some("")).is_err());
}

#[tokio::test]
async fn drain_records_visits_every_record_and_returns_the_skip_count_after_the_drain() {
    let mut seen = Vec::new();
    let skipped = drain_records(stream_with_skips(playlist().into_iter().map(Ok).collect(), 3), |record| {
        seen.push(record.virtual_id());
        ControlFlow::Continue(())
    })
    .await
    .unwrap();
    assert_eq!((seen.len(), skipped), (5, 3));

    let skipped = drain_records(stream_with_skips::<M3uPlaylistItem>(vec![], 0), |_| unreachable!()).await.unwrap();
    assert_eq!(skipped, 0, "a healthy empty stream skips nothing");
}

#[tokio::test]
async fn drain_records_stops_visiting_when_visitor_breaks() {
    let entries = vec![
        Ok(m3u_item(1, "p1", "A", "g", None)),
        Ok(m3u_item(2, "p2", "B", "g", None)),
        Ok(m3u_item(3, "p3", "C", "g", None)),
    ];
    let mut visited = 0_usize;
    let _ = drain_records(stream_with_skips(entries, 0), |_| {
        visited += 1;
        if visited == 2 {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .await
    .unwrap();
    assert_eq!(visited, 2, "drain_records must stop reading once ControlFlow::Break is returned");
}

#[tokio::test]
async fn drain_records_propagates_a_stream_error_and_stops_visiting() {
    let entries = vec![
        Ok(m3u_item(1, "p1", "A", "g", None)),
        Err(TuliproxError::RepositoryM3u("boom".to_string())),
        Ok(m3u_item(2, "p2", "B", "g", None)),
    ];
    let mut visited = 0_usize;
    let result = drain_records(stream_with_skips(entries, 1), |_| {
        visited += 1;
        ControlFlow::Continue(())
    })
    .await;
    assert!(result.is_err());
    assert_eq!(visited, 1, "records behind the error are not visited");
}

#[tokio::test]
async fn read_stored_is_none_without_a_stream_and_runs_the_reader_otherwise() {
    let none = read_stored::<M3uPlaylistItem, usize, _>(None, |_| async { unreachable!() }).await.unwrap();
    assert_eq!(none, None);

    let counted = read_stored(Some(stream_with_skips(playlist().into_iter().map(Ok).collect(), 2)), |records| {
        drain_records(records, |_| ControlFlow::Continue(()))
    })
    .await
    .unwrap();
    assert_eq!(counted, Some(2));
}

/// The allocation-free provider id search of the filter.
fn provider_id_matches(record: &impl StoredPlaylistRecord, needle: &CaseInsensitiveNeedle) -> bool {
    record.with_provider_id(|provider_id| needle.is_in(provider_id))
}

fn needle(text: &str) -> CaseInsensitiveNeedle { CaseInsensitiveNeedle::new(Some(text)).expect("a non-blank needle") }

#[test]
fn xtream_provider_id_matches_substrings_of_the_decimal_id() {
    let record = xtream_item(1, 1234, "n", "g", None);
    assert!(provider_id_matches(&record, &needle("23")));
    assert!(provider_id_matches(&record, &needle("1234")));
    assert!(provider_id_matches(&record, &needle(" 4 ")), "the needle is trimmed");
    assert!(!provider_id_matches(&record, &needle("13")), "digits must be adjacent");
    assert!(!provider_id_matches(&record, &needle("x")), "non-digits never match");
    assert!(!provider_id_matches(&record, &needle("12345")), "a needle longer than the id never matches");
    assert!(!provider_id_matches(&record, &needle("+1234")), "the id has no sign");

    assert!(provider_id_matches(&xtream_item(1, 0, "n", "g", None), &needle("0")), "id 0 has one digit");
    assert!(!provider_id_matches(&xtream_item(1, 0, "n", "g", None), &needle("00")));

    let max = xtream_item(1, u32::MAX, "n", "g", None);
    assert!(provider_id_matches(&max, &needle("4294967295")), "all ten digits");
    assert!(provider_id_matches(&max, &needle("967295")));
    assert!(!provider_id_matches(&max, &needle("42949672950")), "eleven digits cannot match");
}

#[test]
fn m3u_provider_id_matches_case_insensitively() {
    let record = m3u_item(1, "Ab-12", "n", "g", None);
    assert!(provider_id_matches(&record, &needle("b-1")));
    assert!(provider_id_matches(&record, &needle("AB")));
    assert!(!provider_id_matches(&record, &needle("ba")));
    assert!(!provider_id_matches(&record, &needle("ab-123")));
    assert!(provider_id_matches(&m3u_item(1, "Über", "n", "g", None), &needle("üBER")), "non-ASCII needle");
    assert!(!provider_id_matches(&m3u_item(1, "", "n", "g", None), &needle("a")), "an empty id matches nothing");
}

#[test]
fn provider_id_matches_agrees_with_the_materialized_provider_id() {
    let mut ids = vec![0, 1, 9, 10, 99, 100, 999_999_999, 1_000_000_000, 4_294_967_290, u32::MAX - 1, u32::MAX];
    let mut state = 0x9E37_79B9_u32;
    for _ in 0..200 {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        // Vary the digit count: shifting right yields ids of every length.
        ids.push(state >> (state % 32));
    }
    let needles = ["0", "1", "5", "23", "99", "00", "10", "4294967295", "967", "x", "42949672950"];
    for id in ids {
        let record = xtream_item(1, id, "n", "g", None);
        for text in needles {
            let needle = needle(text);
            assert_eq!(
                provider_id_matches(&record, &needle),
                needle.is_in(&record.provider_id()),
                "id {id}, needle {text}"
            );
            assert_eq!(provider_id_matches(&record, &needle), id.to_string().contains(text.trim()), "id {id}, {text}");
        }
    }
}

#[test]
fn filter_searches_the_provider_id_of_both_record_types() {
    let by_provider_id = [ItemSearchField::ProviderId];
    let needle = needle("42");
    let filter = ItemFilter { needle: Some(&needle), search_fields: &by_provider_id, ..no_filter() };
    assert!(filter.matches(&xtream_item(1, 1042, "n", "g", None)));
    assert!(!filter.matches(&xtream_item(1, 1043, "n", "g", None)));
    assert!(filter.matches(&m3u_item(1, "x42y", "n", "g", None)));
    assert!(!filter.matches(&m3u_item(1, "p4", "n", "g", None)));
}

#[test]
fn item_rows_serialize_as_objects_in_field_order() {
    let item = xtream_item(11, 22, "Name", "Group", Some("epg.id"));
    // Deliberately not alphabetical: the output follows the requested order.
    let fields = [ItemField::Name, ItemField::VirtualId, ItemField::Group, ItemField::ProviderId, ItemField::Cluster];
    let row = project(&item, &fields, None, None);
    assert_eq!(
        serde_json::to_string(&row).unwrap(),
        r#"{"name":"Name","virtual_id":11,"group":"Group","provider_id":"22","cluster":"live"}"#
    );
    assert_eq!(serde_json::to_string(&project(&item, &[], None, None)).unwrap(), "{}");
}

#[test]
fn item_rows_serialize_like_the_former_string_keyed_map() {
    let item = xtream_item(11, 22, "Name", "Group", Some("epg.id"));
    let former = |fields: &[ItemField]| -> serde_json::Map<String, serde_json::Value> {
        fields.iter().map(|field| (field.name().to_string(), field_value(&item, *field, None, None))).collect()
    };
    for fields in [DEFAULT_ITEM_FIELDS, ItemField::ALL, &[ItemField::SourceOrdinal, ItemField::Name]] {
        assert_eq!(
            serde_json::to_string(&project(&item, fields, None, None)).unwrap(),
            serde_json::to_string(&former(fields)).unwrap()
        );
    }
}

#[tokio::test]
async fn items_response_carries_the_rows_in_field_order() {
    let fields = [ItemField::Name, ItemField::ProviderId, ItemField::Group];
    let window = PageWindow::resolve(None, Some(2), 50, 500);
    let page = collect_page(stream_of(playlist()), |_| true, &no_filter(), &fields, window).await.unwrap();
    let query = ValidatedItemsQuery::parse(target_query()).unwrap();
    let json = serde_json::to_string(&ItemsResponse::new("target", "t", &query, Some(page))).unwrap();
    assert!(
        json.contains(
            r#""items":[{"name":"BBC One","provider_id":"p1","group":"UK"},{"name":"BBC Two","provider_id":"p2","group":"UK"}]"#
        ),
        "{json}"
    );
}

// ---- override_id -----------------------------------------------------------

/// The alias map of one configured input, as the request builds it from the sources.
fn aliases_for(input_name: &str, input_type: InputType) -> InputAliasMap {
    let input = ConfigInput {
        name: input_name.intern(),
        input_type,
        url: "http://provider.example/get.php?username=secret-user&password=secret-pass".to_string(),
        username: Some("secret-user".to_string()),
        password: Some("secret-pass".to_string()),
        ..ConfigInput::default()
    };
    InputAliasMap::from_inputs(&[Arc::new(input)])
}

#[test]
fn override_id_of_an_xtream_item_is_its_provider_id() {
    let item = xtream_item(1, 4321, "n", "g", None);
    let aliases = aliases_for("input-a", InputType::Xtream);
    assert_eq!(item.override_id(&aliases).as_deref(), Some("4321"));
    assert_eq!(field_value(&item, ItemField::OverrideId, None, Some(&aliases)), "4321");
    let fields = [ItemField::ProviderId, ItemField::OverrideId];
    assert_eq!(
        row_json(&project(&item, &fields, None, Some(&aliases))),
        serde_json::json!({ "provider_id": "4321", "override_id": "4321" })
    );
}

#[test]
fn override_id_of_an_m3u_item_without_numeric_id_is_the_url_hash() {
    let url = "http://provider.example:8080/live/secret-user/secret-pass/channel.m3u8";
    let mut item = m3u_item(1, "", "Hash Chan", "UK", None);
    item.url = url.intern();
    item.provider_id = extract_id_from_url(url).intern();
    let aliases = aliases_for("input-a", InputType::M3u);

    let override_id = item.override_id(&aliases).expect("an m3u url-hash item has an override id");
    assert!(override_id.starts_with("urlhash-v1:"), "{override_id}");
    assert_eq!(field_value(&item, ItemField::OverrideId, None, Some(&aliases)), serde_json::json!(&*override_id));

    // A numeric m3u id is the provider id, not a url hash.
    let numeric = m3u_item(2, "5555", "Num", "UK", None);
    assert_eq!(numeric.override_id(&aliases).as_deref(), Some("5555"));
}

#[test]
fn override_id_of_xtream_target_items_from_m3u_input_without_numeric_id_uses_input_stream_id() {
    let url1 = "http://host:5004/auto/v5.1";
    let url2 = "http://host:5004/auto/v5.2";
    let hash1 = extract_id_from_url(url1);
    let hash2 = extract_id_from_url(url2);
    let aliases = aliases_for("input-a", InputType::M3u);

    let mut m3u1 = m3u_item(1, "", "WRAL HD", "Live", None);
    m3u1.url = url1.intern();
    m3u1.provider_id = hash1.clone().intern();
    m3u1.input_stream_id = hash1.clone().intern();

    let mut m3u2 = m3u_item(2, "", "WRAL DT", "Live", None);
    m3u2.url = url2.intern();
    m3u2.provider_id = hash2.clone().intern();
    m3u2.input_stream_id = hash2.clone().intern();

    let mut xtream1 = xtream_item(1, 0, "WRAL HD", "Live", None);
    xtream1.url = url1.intern();
    xtream1.input_stream_id = hash1.intern();

    let mut xtream2 = xtream_item(2, 0, "WRAL DT", "Live", None);
    xtream2.url = url2.intern();
    xtream2.input_stream_id = hash2.intern();

    let m3u1_id = m3u1.override_id(&aliases).expect("m3u1 override id");
    let m3u2_id = m3u2.override_id(&aliases).expect("m3u2 override id");
    assert_ne!(m3u1_id, m3u2_id);

    let xtream1_id = xtream1.override_id(&aliases).expect("xtream1 override id");
    let xtream2_id = xtream2.override_id(&aliases).expect("xtream2 override id");

    assert_ne!(xtream1_id, xtream2_id);
    assert_eq!(xtream1_id, m3u1_id);
    assert_eq!(xtream2_id, m3u2_id);
}

#[test]
fn override_id_of_target_records_after_url_mapping_matches_input_record() {
    let input_url = "http://host:5004/auto/v5.2";
    let input_hash = extract_id_from_url(input_url);
    let aliases = aliases_for("input-a", InputType::M3u);

    let mut m3u_input = m3u_item(1, "", "WRAL DT", "Live", None);
    m3u_input.url = input_url.intern();
    m3u_input.provider_id = input_hash.clone().intern();
    m3u_input.input_stream_id = input_hash.clone().intern();

    let expected_id = m3u_input.override_id(&aliases).expect("m3u input override id");
    assert!(expected_id.starts_with("urlhash-v1:"), "{expected_id}");

    let mapped_url = "http://other/live/123.ts";

    // Xtream target record after URL mapping
    let mut xtream_target = xtream_item(1, 0, "WRAL DT", "Live", None);
    xtream_target.url = mapped_url.intern();
    xtream_target.input_url = input_url.intern();
    xtream_target.input_stream_id = input_hash.clone().intern();

    assert_eq!(xtream_target.override_id(&aliases).as_deref(), Some(&*expected_id));

    // M3U target record after URL mapping and provider_id rewriting
    let mut m3u_target = m3u_item(1, "mapped-provider-id", "WRAL DT", "Live", None);
    m3u_target.url = mapped_url.intern();
    m3u_target.input_url = input_url.intern();
    m3u_target.input_stream_id = input_hash.intern();

    assert_eq!(m3u_target.override_id(&aliases).as_deref(), Some(&*expected_id));
}

#[test]
fn override_id_of_a_header_from_an_m3u_sourced_target_record_uses_input_stream_id() {
    let url = "http://host:5004/auto/v5.1";
    let hash = extract_id_from_url(url);
    let aliases = aliases_for("input-a", InputType::M3u);

    let mut m3u = m3u_item(1, "", "WRAL HD", "Live", None);
    m3u.url = url.intern();
    m3u.provider_id = hash.clone().intern();
    m3u.input_stream_id = hash.clone().intern();
    let expected = m3u.override_id(&aliases).expect("m3u override id");
    assert!(expected.starts_with("urlhash-v1:"), "{expected}");

    let mut xtream_target = xtream_item(1, 0, "WRAL HD", "Live", None);
    xtream_target.url = url.intern();
    xtream_target.input_stream_id = hash.intern();
    let header: PlaylistItemHeader = PlaylistItem::from(&xtream_target).header;
    assert_eq!(header.id.as_ref(), "0", "the rewritten provider id is not the override identity");
    assert_eq!(header.override_id(&aliases).as_deref(), Some(&*expected));
}

#[test]
fn override_id_of_an_xtream_item_with_empty_input_stream_id_falls_back_to_provider_id() {
    let mut item = xtream_item(1, 4321, "n", "g", None);
    item.input_stream_id = "".intern();
    let aliases = aliases_for("input-a", InputType::Xtream);
    assert_eq!(item.override_id(&aliases).as_deref(), Some("4321"));
}

#[test]
fn override_id_is_computed_only_when_requested() {
    let item = xtream_item(1, 22, "n", "g", None);
    assert!(!DEFAULT_ITEM_FIELDS.contains(&ItemField::OverrideId), "override_id is opt-in");
    let default_row = row_json(&project(&item, DEFAULT_ITEM_FIELDS, None, None));
    assert!(default_row.get("override_id").is_none(), "{default_row}");
    // A projection that does not ask for the id never consults the alias map.
    let fields = [ItemField::ProviderId, ItemField::Name];
    assert_eq!(row_json(&project(&item, &fields, None, None)), serde_json::json!({ "provider_id": "22", "name": "n" }));

    // Requested without a map, or for an input the map does not know, the value is null rather than guessed.
    assert_eq!(field_value(&item, ItemField::OverrideId, None, None), serde_json::Value::Null);
    let empty = InputAliasMap::default();
    assert_eq!(field_value(&item, ItemField::OverrideId, None, Some(&empty)), serde_json::Value::Null);

    // The request only builds the map when the id is projected or searched.
    let plain = ValidatedItemsQuery::parse(target_query()).unwrap();
    assert!(!plain.wants_override_id());
    let projected =
        ValidatedItemsQuery::parse(ItemsQuery { fields: Some(vec!["override_id".to_string()]), ..target_query() })
            .unwrap();
    assert!(projected.wants_override_id());
    let searched = ValidatedItemsQuery::parse(ItemsQuery {
        search: Some("p1".to_string()),
        search_field: Some(vec!["override_id".to_string()]),
        ..target_query()
    })
    .unwrap();
    assert!(searched.wants_override_id());
    let searched_without_text = ValidatedItemsQuery::parse(ItemsQuery {
        search_field: Some(vec!["override_id".to_string()]),
        ..target_query()
    })
    .unwrap();
    assert!(!searched_without_text.wants_override_id(), "without search text nothing is searched");
}

#[test]
fn search_by_override_id_is_exact() {
    let aliases = aliases_for("input-a", InputType::Xtream);
    let by_override_id = [ItemSearchField::OverrideId];

    let exact = needle("1042");
    let filter =
        ItemFilter { needle: Some(&exact), search_fields: &by_override_id, aliases: Some(&aliases), ..no_filter() };
    assert!(filter.matches(&xtream_item(1, 1042, "n", "g", None)));
    assert!(!filter.matches(&xtream_item(1, 1043, "n", "g", None)));

    // Unlike provider_id, override_id is not a substring match: part of a hash is not the item.
    let part = needle("042");
    let filter =
        ItemFilter { needle: Some(&part), search_fields: &by_override_id, aliases: Some(&aliases), ..no_filter() };
    assert!(!filter.matches(&xtream_item(1, 1042, "n", "g", None)));

    // Without the alias map the field cannot match anything.
    let filter = ItemFilter { needle: Some(&exact), search_fields: &by_override_id, ..no_filter() };
    assert!(!filter.matches(&xtream_item(1, 1042, "n", "g", None)));
}

fn media_server_record(
    virtual_id: u32,
    name: &str,
    group: &str,
    cluster: XtreamCluster,
    item_type: PlaylistItemType,
) -> XtreamPlaylistItem {
    let mut item = xtream_item(virtual_id, virtual_id, name, group, None);
    item.xtream_cluster = cluster;
    item.item_type = item_type;
    item
}

/// Persists a media-server catalog the way the processor does: one UUID-keyed
/// `XtreamPlaylistItem` database in the input's storage directory.
async fn seed_media_server_playlist(
    app_state: &Arc<crate::api::model::AppState>,
    input: &ConfigInput,
    records: Vec<(UUIDType, XtreamPlaylistItem)>,
) -> std::path::PathBuf {
    let storage_dir = app_state.app_config.config.load().storage_dir.clone();
    let storage = crate::repository::get_input_storage_path(&input.name, &storage_dir).await.expect("storage dir");
    let path = crate::repository::get_input_media_server_playlist_file_path(&storage, &input.name);
    let mut tree = crate::repository::BPlusTree::<UUIDType, XtreamPlaylistItem>::new();
    for (uuid, record) in records {
        tree.insert(uuid, record);
    }
    tree.store(&path).expect("media-server catalog is written");
    path
}

#[tokio::test]
async fn media_server_input_is_queried_from_its_stored_catalog() {
    let temp = tempfile::tempdir().expect("temp dir");
    let storage_dir = temp.path().join("storage");
    std::fs::create_dir_all(&storage_dir).expect("storage dir");
    let config = crate::model::Config {
        storage_dir: storage_dir.to_string_lossy().into_owned(),
        ..crate::model::Config::default()
    };
    let app_state = crate::api::model::create_test_app_state(config);
    let input = ConfigInput {
        id: 4,
        name: "ms_input".into(),
        input_type: InputType::Jellyfin,
        url: "http://127.0.0.1:1".into(),
        enabled: true,
        ..ConfigInput::default()
    };
    let sources =
        crate::model::SourcesConfig { inputs: vec![Arc::new(input.clone())], ..crate::model::SourcesConfig::default() };
    app_state.app_config.sources.store(Arc::new(sources));

    let uuid = |suffix: u8| UUIDType::from_valid_uuid(&format!("00000000-0000-4000-8000-0000000000{suffix:02}"));
    seed_media_server_playlist(
        &app_state,
        &input,
        vec![
            (uuid(1), media_server_record(100, "Movie A", "Movies", XtreamCluster::Video, PlaylistItemType::Video)),
            (uuid(2), media_server_record(200, "Show B", "Shows", XtreamCluster::Series, PlaylistItemType::SeriesInfo)),
            (
                uuid(3),
                media_server_record(201, "Show B S01E01", "Shows", XtreamCluster::Series, PlaylistItemType::Series),
            ),
        ],
    )
    .await;

    let query = |cluster: &str| ItemsQuery {
        input: Some("ms_input".to_string()),
        cluster: Some(cluster.to_string()),
        ..ItemsQuery::default()
    };

    let videos = run_items_query(&app_state, query("video")).await.expect("video query");
    assert_eq!(videos["cluster"], "video");
    assert_eq!(videos["total_matched"], 1);
    assert_eq!(videos["items"][0]["name"], "Movie A");

    let series = run_items_query(&app_state, query("series")).await.expect("series query");
    assert_eq!(series["cluster"], "series");
    assert_eq!(series["total_matched"], 1, "episode rows stay hidden like in the target listing");
    assert_eq!(series["items"][0]["name"], "Show B");

    let live = run_items_query(&app_state, query("live")).await.expect("live query");
    assert_eq!(live["total_matched"], 0, "a media-server catalog has no live channels");
}

#[test]
fn summarize_input_reports_media_server_clusters() {
    #[derive(Clone)]
    struct MediaHost;
    impl shared::model::PluginHost for MediaHost {
        fn provides(&self, hook: shared::model::PluginHook, plugin: &str) -> bool {
            hook == shared::model::PluginHook::MediaFetch && plugin == "media-plugin"
        }
    }

    let no_plugins = shared::model::NoPlugins;
    let media_server =
        ConfigInput { name: "ms_input".into(), input_type: InputType::Jellyfin, ..ConfigInput::default() };
    assert_eq!(summarize_input(&media_server, &no_plugins).clusters, ["video", "series"]);

    let m3u = ConfigInput { name: "m3u".into(), input_type: InputType::M3u, ..ConfigInput::default() };
    assert_eq!(summarize_input(&m3u, &no_plugins).clusters, ["live", "video", "series"]);

    let plugin = ConfigInput { name: "plugin".into(), input_type: InputType::Plugin, ..ConfigInput::default() };
    assert_eq!(summarize_input(&plugin, &no_plugins).clusters.len(), 0);

    let media_plugin = ConfigInput {
        name: "media_plugin".into(),
        input_type: InputType::Plugin,
        plugin: Some("media-plugin".into()),
        ..ConfigInput::default()
    };
    assert_eq!(summarize_input(&media_plugin, &MediaHost).clusters, ["video", "series"]);
}

fn row(id: i64) -> ItemRow { ItemRow(vec![("virtual_id", serde_json::json!(id))]) }

fn row_ids(rows: &[ItemRow]) -> Vec<i64> {
    rows.iter()
        .map(|row| serde_json::to_value(row).expect("row json")["virtual_id"].as_i64().expect("virtual id"))
        .collect()
}

#[test]
fn effective_hidden_target_delta_wins_over_input() {
    let hidden = ItemOverride { hidden: FieldDelta::Set(true), ..Default::default() };
    let shown = ItemOverride { hidden: FieldDelta::Set(false), ..Default::default() };
    let cleared = ItemOverride { hidden: FieldDelta::Clear, ..Default::default() };
    let plain = ItemOverride::default();
    assert!(effective_hidden(Some(&hidden), None));
    assert!(!effective_hidden(Some(&hidden), Some(&cleared)));
    assert!(!effective_hidden(Some(&hidden), Some(&shown)));
    assert!(effective_hidden(Some(&cleared), Some(&hidden)));
    assert!(!effective_hidden(Some(&cleared), None));
    assert!(!effective_hidden(None, Some(&plain)));
    assert!(!effective_hidden(None, None));
}

#[test]
fn merge_hidden_items_slices_by_global_position() {
    let window = |offset: usize, limit: usize| PageWindow { offset, limit, limit_clamped: false };
    let preset =
        || ItemPage { total_matched: 2, skipped_records: 0, items: vec![row(1), row(2)], matched_keys: HashSet::new() };
    let hidden = || vec![row(101), row(102), row(103)];

    let mut page = preset();
    merge_hidden_items(&mut page, hidden(), window(0, 2));
    assert_eq!(page.total_matched, 5);
    assert_eq!(row_ids(&page.items), vec![1, 2]);

    let mut page = preset();
    page.items = vec![row(2)];
    merge_hidden_items(&mut page, hidden(), window(1, 3));
    assert_eq!(page.total_matched, 5);
    assert_eq!(row_ids(&page.items), vec![2, 101, 102]);

    let mut page = ItemPage { total_matched: 2, skipped_records: 0, items: Vec::new(), matched_keys: HashSet::new() };
    merge_hidden_items(&mut page, hidden(), window(4, 10));
    assert_eq!(row_ids(&page.items), vec![103]);

    let mut page = ItemPage { total_matched: 2, skipped_records: 0, items: Vec::new(), matched_keys: HashSet::new() };
    merge_hidden_items(&mut page, hidden(), window(5, 10));
    assert_eq!(page.total_matched, 5);
    assert_eq!(row_ids(&page.items), Vec::<i64>::new());

    // An offset at the usize ceiling must not overflow the
    // exclusive end; the total still counts every hidden row.
    let mut page = ItemPage { total_matched: 2, skipped_records: 0, items: Vec::new(), matched_keys: HashSet::new() };
    merge_hidden_items(&mut page, hidden(), window(usize::MAX, 1));
    assert_eq!(page.total_matched, 5);
    assert_eq!(row_ids(&page.items), Vec::<i64>::new());
}

// -----------------------------------------------------------------------------------------
// Hidden overlay counting seam: one pass per input, then cache hits with no pass at all.
// -----------------------------------------------------------------------------------------

const HIDDEN_TARGET: &str = "hidden-target";
const HIDDEN_INPUT: &str = "input-a";

struct HiddenFixture {
    _dir: tempfile::TempDir,
    app_state: Arc<AppState>,
    target: Arc<ConfigTarget>,
}

fn hidden_header(id: &str, name: &str, group: &str) -> PlaylistItemHeader {
    PlaylistItemHeader {
        id: id.intern(),
        name: name.intern(),
        title: name.intern(),
        group: group.intern(),
        url: format!("http://provider.example/live/{id}.ts").intern(),
        input_name: HIDDEN_INPUT.intern(),
        input_stream_id: id.intern(),
        item_type: PlaylistItemType::Live,
        xtream_cluster: XtreamCluster::Live,
        ..Default::default()
    }
}

fn hidden_row_names(rows: &[ItemRow]) -> Vec<String> {
    rows.iter()
        .map(|row| serde_json::to_value(row).expect("row json")["name"].as_str().expect("name").to_string())
        .collect()
}

fn hidden_fixture() -> HiddenFixture {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().to_path_buf();
    let config_dir = root.join("config");
    let storage_dir = root.join("storage");
    let backup_dir = root.join("backup");
    for path in [&config_dir, &storage_dir, &backup_dir] {
        std::fs::create_dir_all(path).expect("fixture dir");
    }
    let config = Config {
        storage_dir: storage_dir.to_string_lossy().into_owned(),
        backup_dir: Some(backup_dir.to_string_lossy().into_owned()),
        ..Config::default()
    };
    let app_state = create_test_app_state(config);
    app_state.app_config.paths.store(Arc::new(ConfigPaths {
        home_path: String::new(),
        config_path: config_dir.to_string_lossy().into_owned(),
        storage_path: storage_dir.to_string_lossy().into_owned(),
        config_file_path: String::new(),
        sources_file_path: String::new(),
        mapping_file_path: None,
        mapping_files_used: None,
        template_file_path: None,
        template_files_used: None,
        failover_file_path: None,
        api_proxy_file_path: String::new(),
        custom_stream_response_path: None,
    }));
    let input = Arc::new(ConfigInput {
        id: 1,
        enabled: true,
        name: HIDDEN_INPUT.intern(),
        input_type: InputType::M3u,
        url: "http://provider.example/playlist.m3u?username=secret-user&password=secret-pass".to_string(),
        username: Some("secret-user".to_string()),
        password: Some("secret-pass".to_string()),
        ..ConfigInput::default()
    });
    let target = Arc::new(ConfigTarget {
        managed_channels: Vec::new(),
        curation: None,
        id: 1,
        enabled: true,
        name: HIDDEN_TARGET.to_string(),
        options: Some(ConfigTargetOptions::default()),
        sort: None,
        filter: Filter::default().into(),
        output: vec![TargetOutput::M3u(M3uTargetOutput {
            filename: None,
            include_type_in_url: false,
            mask_redirect_url: false,
            filter: None,
        })],
        rename: None,
        mapping_ids: None,
        mapping: Arc::new(ArcSwapOption::new(None)),
        favourites: None,
        processing_order: ProcessingOrder::default(),
        execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
        watch: None,
        use_memory_cache: false,
    });
    let inputs = vec![input];
    app_state.app_config.sources.store(Arc::new(SourcesConfig {
        group_lookup: shared::model::provider_saturation::build_group_lookup(&inputs),
        inputs,
        sources: vec![ConfigSource { inputs: vec![HIDDEN_INPUT.intern()], targets: vec![target.clone()] }],
        ..SourcesConfig::default()
    }));
    HiddenFixture { _dir: dir, app_state, target }
}

async fn set_hidden(fixture: &HiddenFixture, id: &str, hidden: bool) {
    let scope = OverrideScope::Input(HIDDEN_INPUT.to_string());
    let repository = fixture.app_state.override_repository();
    let revision = repository.revision(&scope).await.expect("current revision");
    let patch = OverridePatchItem {
        kind: OverrideItemKind::Live,
        input: None,
        id: id.to_string(),
        patch: ItemOverridePatch { hidden: Some(OverrideFieldOp::Set(hidden)), ..Default::default() },
        hint: String::new(),
    };
    repository.apply_patches(&scope, &revision, vec![patch]).await.expect("hidden override applies");
}

fn counting_opener(
    records: Arc<Vec<PlaylistItemHeader>>,
    passes: Arc<AtomicUsize>,
    decoded: Arc<AtomicUsize>,
) -> impl FnMut(Arc<ConfigInput>, XtreamCluster) -> std::future::Ready<Option<super::HiddenHeaderStream>> {
    move |_input: Arc<ConfigInput>, _cluster: XtreamCluster| {
        passes.fetch_add(1, Ordering::SeqCst);
        let decoded = Arc::clone(&decoded);
        let items: Vec<Result<PlaylistItemHeader, TuliproxError>> = records.iter().cloned().map(Ok).collect();
        std::future::ready(Some(super::HiddenHeaderStream::new(
            <_ as futures::StreamExt>::boxed(<_ as futures::StreamExt>::map(
                futures::stream::iter(items),
                move |entry| {
                    decoded.fetch_add(1, Ordering::SeqCst);
                    entry
                },
            )),
            None,
        )))
    }
}

#[tokio::test]
async fn hidden_overlay_decodes_each_input_once_then_hits_the_cache() {
    let fixture = hidden_fixture();
    for id in ["101", "102", "103"] {
        set_hidden(&fixture, id, true).await;
    }
    let records = Arc::new(vec![
        hidden_header("102", "Hidden Two", "Sport"),
        hidden_header("999", "Other", "Sport"),
        hidden_header("101", "Hidden One", "News"),
        hidden_header("103", "Hidden Three", "Sport"),
        hidden_header("104", "After The Wanted Ones", "Sport"),
    ]);
    let passes = Arc::new(AtomicUsize::new(0));
    let decoded = Arc::new(AtomicUsize::new(0));
    let mut opener = counting_opener(records, Arc::clone(&passes), Arc::clone(&decoded));
    let filter = no_filter();

    let rows = hidden_overlay_items_with_opener(
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &filter,
        &[ItemField::Name],
        &mut opener,
        &std::collections::HashSet::new(),
    )
    .await;
    assert_eq!(passes.load(Ordering::SeqCst), 1, "three hidden items of one input take one pass");
    assert_eq!(decoded.load(Ordering::SeqCst), 4, "the pass stops after the third wanted record");
    assert_eq!(hidden_row_names(&rows), vec!["Hidden One", "Hidden Two", "Hidden Three"]);
    assert_eq!(fixture.app_state.hidden_overlay_cache_len(), 1);

    // Filter and projection still run per request on the cached rows, with no new pass.
    let news_only = ItemFilter { group: Some("News"), ..no_filter() };
    let filtered = hidden_overlay_items_with_opener(
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &news_only,
        &[ItemField::Name],
        &mut opener,
        &std::collections::HashSet::new(),
    )
    .await;
    assert_eq!(hidden_row_names(&filtered), vec!["Hidden One"]);
    assert_eq!(passes.load(Ordering::SeqCst), 1, "the cache hit decodes zero times");
    assert_eq!(decoded.load(Ordering::SeqCst), 4);

    // Showing one item again changes the override revision and invalidates the entry.
    set_hidden(&fixture, "102", false).await;
    let reshown = hidden_overlay_items_with_opener(
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &filter,
        &[ItemField::Name],
        &mut opener,
        &std::collections::HashSet::new(),
    )
    .await;
    assert_eq!(passes.load(Ordering::SeqCst), 2, "the changed override forces one new pass");
    assert_eq!(hidden_row_names(&reshown), vec!["Hidden One", "Hidden Three"]);
}

#[tokio::test]
async fn hidden_overlay_without_hidden_items_never_decodes_an_input() {
    let fixture = hidden_fixture();
    let records = Arc::new(vec![hidden_header("101", "Visible", "News")]);
    let passes = Arc::new(AtomicUsize::new(0));
    let decoded = Arc::new(AtomicUsize::new(0));
    let mut opener = counting_opener(records, Arc::clone(&passes), Arc::clone(&decoded));
    let rows = hidden_overlay_items_with_opener(
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &no_filter(),
        &[ItemField::Name],
        &mut opener,
        &std::collections::HashSet::new(),
    )
    .await;
    assert_eq!(rows.len(), 0);
    assert_eq!(passes.load(Ordering::SeqCst), 0, "nothing hidden means no input pass at all");
    assert_eq!(decoded.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.app_state.hidden_overlay_cache_len(), 1, "the empty result is cached");
}

#[tokio::test]
async fn hidden_vod_item_does_not_scan_a_live_listing() {
    let fixture = hidden_fixture();
    // One hidden Vod item only: a Live listing has nothing hidden to resolve.
    let scope = OverrideScope::Input(HIDDEN_INPUT.to_string());
    let repository = fixture.app_state.override_repository();
    let revision = repository.revision(&scope).await.expect("current revision");
    let patch = OverridePatchItem {
        kind: OverrideItemKind::Vod,
        input: None,
        id: "201".to_string(),
        patch: ItemOverridePatch { hidden: Some(OverrideFieldOp::Set(true)), ..Default::default() },
        hint: String::new(),
    };
    repository.apply_patches(&scope, &revision, vec![patch]).await.expect("hidden override applies");

    let records = Arc::new(vec![hidden_header("101", "Live One", "News"), hidden_header("102", "Live Two", "Sport")]);
    let passes = Arc::new(AtomicUsize::new(0));
    let decoded = Arc::new(AtomicUsize::new(0));
    let mut opener = counting_opener(records, Arc::clone(&passes), Arc::clone(&decoded));
    let rows = hidden_overlay_items_with_opener(
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &no_filter(),
        &[ItemField::Name],
        &mut opener,
        &std::collections::HashSet::new(),
    )
    .await;
    assert_eq!(rows.len(), 0);
    assert_eq!(passes.load(Ordering::SeqCst), 0, "a hidden Vod item never makes a Live listing scan the input");
    assert_eq!(decoded.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn hidden_overlay_excludes_items_present_in_the_stored_target() {
    let fixture = hidden_fixture();
    for id in ["101", "102"] {
        set_hidden(&fixture, id, true).await;
    }
    let records =
        Arc::new(vec![hidden_header("101", "Hidden One", "News"), hidden_header("102", "Hidden Two", "Sport")]);
    let passes = Arc::new(AtomicUsize::new(0));
    let decoded = Arc::new(AtomicUsize::new(0));
    let mut opener = counting_opener(records, Arc::clone(&passes), Arc::clone(&decoded));
    // Item 101 is still present in the stored target database (hidden
    // after its last rebuild): the overlay must not list it twice.
    let exclude: std::collections::HashSet<(String, &'static str, String)> =
        [(HIDDEN_INPUT.to_string(), "live", "101".to_string())].into_iter().collect();
    let rows = hidden_overlay_items_with_opener(
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &no_filter(),
        &[ItemField::Name],
        &mut opener,
        &exclude,
    )
    .await;
    assert_eq!(hidden_row_names(&rows), vec!["Hidden Two"]);
}

#[tokio::test]
async fn collect_page_with_aliases_does_not_accumulate_matched_keys() {
    let aliases = aliases_for("input-a", InputType::Xtream);
    let filter = ItemFilter { aliases: Some(&aliases), ..no_filter() };
    let records = vec![
        xtream_item(1, 101, "One", "UK", None),
        xtream_item(2, 102, "Two", "UK", None),
        xtream_item(3, 103, "Three", "UK", None),
    ];
    let window = PageWindow::resolve(None, Some(1), 50, 500);
    let page = collect_page(stream_of(records), |_| true, &filter, &[ItemField::Name], window).await.unwrap();
    assert_eq!(page.total_matched, 3);
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.matched_keys.len(), 0, "a plain page scan must not accumulate one key per matched record");
}

#[tokio::test]
async fn collect_page_tracked_retains_only_hidden_intersection_keys() {
    let aliases = aliases_for("input-a", InputType::Xtream);
    let filter = ItemFilter { aliases: Some(&aliases), ..no_filter() };
    let records = vec![
        xtream_item(1, 101, "One", "UK", None),
        xtream_item(2, 102, "Two", "UK", None),
        // A favourite copy of the hidden row shares its key:
        // counting and projecting still see both stored rows, but
        // the tracked key set deduplicates the key.
        xtream_item(4, 102, "Two copy", "UK", None),
        xtream_item(3, 103, "Three", "UK", None),
    ];
    let track: HashSet<(String, &'static str, String)> =
        [("input-a".to_string(), "live", "102".to_string())].into_iter().collect();
    let window = PageWindow::resolve(None, Some(1), 50, 500);
    let page = collect_page_tracked(stream_of(records), |_| true, &filter, &[ItemField::Name], window, Some(&track))
        .await
        .unwrap();
    assert_eq!(page.total_matched, 4);
    assert_eq!(page.matched_keys.len(), 1, "duplicate favourite copies share one tracked key");
    assert_eq!(
        page.matched_keys,
        [("input-a".to_string(), "live", "102".to_string())].into_iter().collect::<HashSet<_>>(),
        "only the hidden intersection key is retained"
    );
}

#[tokio::test]
async fn production_hidden_opener_reads_enabled_m3u_alias_databases() {
    let fixture = hidden_fixture();
    let app_config = &fixture.app_state.app_config;
    let storage_dir = app_config.config.load().storage_dir.clone();
    let mut parent_input = (*app_config.sources.load().inputs[0]).clone();
    parent_input.aliases = Some(vec![tuliprox_core::model::ConfigInputAlias {
        id: 2,
        name: "input-a-alias".intern(),
        url: "http://provider.example/alias.m3u".to_string(),
        username: None,
        password: None,
        priority: 0,
        max_connections: 1,
        exp_date: None,
        enabled: true,
        stalker: None,
        account_disabled_reason: None,
    }]);
    let parent_arc = Arc::new(parent_input);
    for (name, mut record) in [
        ("input-a", m3u_item(1, "p1", "Parent One", "News", None)),
        ("input-a-alias", m3u_item(2, "p2", "Alias Only", "News", None)),
    ] {
        record.input_name = name.intern();
        let group_name = record.group.clone();
        let group = shared::model::PlaylistGroup {
            id: 1,
            title: group_name,
            xtream_cluster: XtreamCluster::Live,
            channels: vec![PlaylistItem::from(&record)],
        };
        let storage_path = crate::repository::get_input_storage_path(name, &storage_dir).await.unwrap();
        let path = crate::repository::get_input_m3u_playlist_file_path(&storage_path, &Arc::from(name));
        crate::repository::persist_input_m3u_playlist(app_config, &path, &[group]).await.unwrap();
    }

    let mut opener = production_hidden_opener(&fixture.app_state);
    let mut stream = opener(Arc::clone(&parent_arc), XtreamCluster::Live).await.expect("hidden opener stream");
    let mut names = Vec::new();
    while let Some(entry) = futures::StreamExt::next(&mut stream).await {
        names.push(entry.unwrap().name.to_string());
    }
    names.sort();
    assert_eq!(names, vec!["Alias Only".to_string(), "Parent One".to_string()]);
}

#[tokio::test]
async fn production_hidden_opener_keeps_parent_rows_when_an_alias_database_is_missing() {
    let fixture = hidden_fixture();
    let app_config = &fixture.app_state.app_config;
    let storage_dir = app_config.config.load().storage_dir.clone();
    let mut parent_input = (*app_config.sources.load().inputs[0]).clone();
    parent_input.aliases = Some(vec![tuliprox_core::model::ConfigInputAlias {
        id: 2,
        name: "input-a-alias".intern(),
        url: "http://provider.example/alias.m3u".to_string(),
        username: None,
        password: None,
        priority: 0,
        max_connections: 1,
        exp_date: None,
        enabled: true,
        stalker: None,
        account_disabled_reason: None,
    }]);
    let parent_arc = Arc::new(parent_input);
    // Only the parent database exists: the alias has not stored its
    // first playlist yet.
    let mut record = m3u_item(1, "p1", "Parent One", "News", None);
    record.input_name = "input-a".intern();
    let group_name = record.group.clone();
    let group = shared::model::PlaylistGroup {
        id: 1,
        title: group_name,
        xtream_cluster: XtreamCluster::Live,
        channels: vec![PlaylistItem::from(&record)],
    };
    let storage_path = crate::repository::get_input_storage_path("input-a", &storage_dir).await.unwrap();
    let path = crate::repository::get_input_m3u_playlist_file_path(&storage_path, &Arc::from("input-a"));
    crate::repository::persist_input_m3u_playlist(app_config, &path, &[group]).await.unwrap();

    let mut opener = production_hidden_opener(&fixture.app_state);
    let mut stream =
        opener(Arc::clone(&parent_arc), XtreamCluster::Live).await.expect("the opened parent stream resolves rows");
    let mut names = Vec::new();
    while let Some(entry) = futures::StreamExt::next(&mut stream).await {
        names.push(entry.unwrap().name.to_string());
    }
    assert_eq!(names, vec!["Parent One".to_string()]);
    assert!(stream.skipped_records() > 0, "the missing alias stream marks the group incomplete");
}

#[tokio::test]
async fn hidden_overlay_unhide_last_item_caches_the_empty_result() {
    let fixture = hidden_fixture();
    set_hidden(&fixture, "101", true).await;
    let records = Arc::new(vec![hidden_header("101", "Hidden One", "News")]);
    let passes = Arc::new(AtomicUsize::new(0));
    let decoded = Arc::new(AtomicUsize::new(0));
    let mut opener = counting_opener(records, Arc::clone(&passes), Arc::clone(&decoded));
    let rows = hidden_overlay_items_with_opener(
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &no_filter(),
        &[ItemField::Name],
        &mut opener,
        &std::collections::HashSet::new(),
    )
    .await;
    assert_eq!(hidden_row_names(&rows), vec!["Hidden One"]);
    assert_eq!(fixture.app_state.hidden_overlay_cache_len(), 1);

    set_hidden(&fixture, "101", false).await;
    let rows = hidden_overlay_items_with_opener(
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &no_filter(),
        &[ItemField::Name],
        &mut opener,
        &std::collections::HashSet::new(),
    )
    .await;
    assert_eq!(rows.len(), 0);
    assert_eq!(
        fixture.app_state.hidden_overlay_cache_len(),
        1,
        "unhiding the last item caches the empty result under the new fingerprint"
    );
}

#[tokio::test]
async fn hidden_overlay_orphaned_hidden_ids_cache_the_empty_result() {
    let fixture = hidden_fixture();
    // The provider removed item 999; its hidden override stays until the
    // orphans cleanup, so resolving it scans the input and finds nothing.
    set_hidden(&fixture, "999", true).await;
    let records =
        Arc::new(vec![hidden_header("101", "Visible One", "News"), hidden_header("102", "Visible Two", "Sport")]);
    let passes = Arc::new(AtomicUsize::new(0));
    let decoded = Arc::new(AtomicUsize::new(0));
    let mut opener = counting_opener(records, Arc::clone(&passes), Arc::clone(&decoded));
    let filter = no_filter();

    let rows = hidden_overlay_items_with_opener(
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &filter,
        &[ItemField::Name],
        &mut opener,
        &std::collections::HashSet::new(),
    )
    .await;
    assert_eq!(rows.len(), 0);
    assert_eq!(passes.load(Ordering::SeqCst), 1, "the orphaned id forces one full input pass");
    assert_eq!(decoded.load(Ordering::SeqCst), 2, "the pass scans the input to its end");
    assert_eq!(fixture.app_state.hidden_overlay_cache_len(), 1, "the empty result is cached");

    let rows = hidden_overlay_items_with_opener(
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &filter,
        &[ItemField::Name],
        &mut opener,
        &std::collections::HashSet::new(),
    )
    .await;
    assert_eq!(rows.len(), 0);
    assert_eq!(passes.load(Ordering::SeqCst), 1, "the cached empty result needs no new pass");
    assert_eq!(decoded.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn hidden_overlay_concurrent_resolves_share_one_input_pass() {
    let fixture = hidden_fixture();
    set_hidden(&fixture, "101", true).await;
    let records = Arc::new(vec![hidden_header("101", "Hidden One", "News")]);
    let passes = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Notify::new());

    let make_opener = |passes: Arc<AtomicUsize>, release: Arc<tokio::sync::Notify>| {
        let records = Arc::clone(&records);
        move |_input: Arc<ConfigInput>, _cluster: XtreamCluster| {
            passes.fetch_add(1, Ordering::SeqCst);
            let records = Arc::clone(&records);
            let release = Arc::clone(&release);
            Box::pin(async move {
                release.notified().await;
                let items: Vec<Result<PlaylistItemHeader, TuliproxError>> = records.iter().cloned().map(Ok).collect();
                Some(super::HiddenHeaderStream::new(
                    <_ as futures::StreamExt>::boxed(futures::stream::iter(items)),
                    None,
                ))
            })
                as std::pin::Pin<Box<dyn std::future::Future<Output = Option<super::HiddenHeaderStream>> + Send>>
        }
    };

    let spawn_call = |fixture_state: Arc<AppState>, target: Arc<ConfigTarget>, opener| {
        tokio::spawn(async move {
            let filter = no_filter();
            let mut opener = opener;
            hidden_overlay_items_with_opener(
                &fixture_state,
                &target,
                XtreamCluster::Live,
                &filter,
                &[ItemField::Name],
                &mut opener,
                &std::collections::HashSet::new(),
            )
            .await
        })
    };

    let first = spawn_call(
        Arc::clone(&fixture.app_state),
        Arc::clone(&fixture.target),
        make_opener(Arc::clone(&passes), Arc::clone(&release)),
    );
    // Wait until the first resolve is inside its input pass.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while passes.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first resolve reaches the opener");
    let second = spawn_call(
        Arc::clone(&fixture.app_state),
        Arc::clone(&fixture.target),
        make_opener(Arc::clone(&passes), Arc::clone(&release)),
    );
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let passes_while_blocked = passes.load(Ordering::SeqCst);
    release.notify_waiters();
    let first_rows = tokio::time::timeout(std::time::Duration::from_secs(5), first)
        .await
        .expect("first resolve finished in time")
        .expect("first resolve finished");
    let second_rows = tokio::time::timeout(std::time::Duration::from_secs(5), second)
        .await
        .expect("second resolve finished in time")
        .expect("second resolve finished");
    assert_eq!(passes_while_blocked, 1, "the second resolve waits instead of starting its own pass");
    assert_eq!(passes.load(Ordering::SeqCst), 1, "both resolves share one input pass");
    assert_eq!(hidden_row_names(&first_rows), vec!["Hidden One"]);
    assert_eq!(hidden_row_names(&second_rows), vec!["Hidden One"]);
}

#[tokio::test]
async fn hidden_overlay_failed_resolve_is_not_cached() {
    let fixture = hidden_fixture();
    for id in ["101", "102"] {
        set_hidden(&fixture, id, true).await;
    }
    let passes = Arc::new(AtomicUsize::new(0));
    let records =
        Arc::new(vec![hidden_header("101", "Hidden One", "News"), hidden_header("102", "Hidden Two", "Sport")]);
    let make_opener = |passes: Arc<AtomicUsize>| {
        let records = Arc::clone(&records);
        move |_input: Arc<ConfigInput>, _cluster: XtreamCluster| {
            let pass = passes.fetch_add(1, Ordering::SeqCst);
            let records = Arc::clone(&records);
            let items: Vec<Result<PlaylistItemHeader, TuliproxError>> = if pass == 0 {
                vec![Ok(records[0].clone()), Err(TuliproxError::RepositoryM3u("torn read".to_string()))]
            } else {
                records.iter().cloned().map(Ok).collect()
            };
            std::future::ready(Some(super::HiddenHeaderStream::new(
                <_ as futures::StreamExt>::boxed(futures::stream::iter(items)),
                None,
            )))
        }
    };
    let mut opener = make_opener(Arc::clone(&passes));
    let filter = no_filter();

    let rows = hidden_overlay_items_with_opener(
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &filter,
        &[ItemField::Name],
        &mut opener,
        &std::collections::HashSet::new(),
    )
    .await;
    assert_eq!(hidden_row_names(&rows), vec!["Hidden One"], "the torn pass serves its partial rows once");
    assert_eq!(fixture.app_state.hidden_overlay_cache_len(), 0, "a failed resolve must not be cached");

    let rows = hidden_overlay_items_with_opener(
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &filter,
        &[ItemField::Name],
        &mut opener,
        &std::collections::HashSet::new(),
    )
    .await;
    assert_eq!(hidden_row_names(&rows), vec!["Hidden One", "Hidden Two"], "the retry rescans and finds both");
    assert_eq!(passes.load(Ordering::SeqCst), 2, "the retry takes a second pass");
    assert_eq!(fixture.app_state.hidden_overlay_cache_len(), 1, "the complete resolve is cached");
}

#[tokio::test]
async fn hidden_resolve_error_with_nothing_pending_stays_complete() {
    let group =
        HiddenGroup { parent: HIDDEN_INPUT.to_string(), input: Arc::new(ConfigInput::default()), wanted: Vec::new() };
    let mut opener = |_input: Arc<ConfigInput>, _cluster: XtreamCluster| {
        std::future::ready(Some(super::HiddenHeaderStream::new(
            <_ as futures::StreamExt>::boxed(futures::stream::iter(vec![Err::<PlaylistItemHeader, TuliproxError>(
                TuliproxError::RepositoryM3u("torn read".to_string()),
            )])),
            None,
        )))
    };
    let (rows, complete, _unresolved) =
        resolve_hidden_rows(vec![group], XtreamCluster::Live, &aliases_for(HIDDEN_INPUT, InputType::M3u), &mut opener)
            .await;
    assert!(rows.is_empty());
    assert!(complete, "an error with nothing pending must not mark the resolve incomplete");
}

#[test]
fn read_revisions_match_requires_every_supplying_file_revision() {
    use crate::api::model::{HiddenInputFingerprint, HiddenOverlayFingerprint};
    use std::collections::HashMap as StdHashMap;

    let fingerprint = HiddenOverlayFingerprint {
        target_revision: "target-r1".to_string(),
        aliases: Vec::new(),
        inputs: vec![HiddenInputFingerprint {
            parent: HIDDEN_INPUT.to_string(),
            override_revision: "input-r1".to_string(),
            db_len: 10,
            db_mtime_nanos: 20,
            catalog_identity: 0,
        }],
    };
    let collected = |complete: bool, target: Option<&str>, input: Option<&str>| CollectedHidden {
        keys: std::collections::BTreeMap::default(),
        complete,
        target_revision: target.map(str::to_string),
        input_revisions: input
            .map_or_else(StdHashMap::new, |rev| StdHashMap::from([(HIDDEN_INPUT.to_string(), rev.to_string())])),
    };

    assert!(read_revisions_match(&fingerprint, &collected(true, Some("target-r1"), Some("input-r1"))));
    assert!(
        !read_revisions_match(&fingerprint, &collected(true, Some("target-r2"), Some("input-r1"))),
        "a newer target read than the key must not cache"
    );
    assert!(
        !read_revisions_match(&fingerprint, &collected(true, Some("target-r1"), Some("input-r2"))),
        "a newer input read than the key must not cache"
    );
    assert!(
        !read_revisions_match(&fingerprint, &collected(true, Some("target-r1"), None)),
        "a missing input revision must not cache"
    );
    assert!(
        !read_revisions_match(&fingerprint, &collected(false, Some("target-r1"), Some("input-r1"))),
        "an incomplete collect must not cache"
    );
}

#[tokio::test]
async fn hidden_resolve_with_skipped_records_is_incomplete() {
    let group = HiddenGroup {
        parent: HIDDEN_INPUT.to_string(),
        input: Arc::new(ConfigInput::default()),
        wanted: vec![HiddenWanted {
            kind: OverrideItemKind::Live,
            kind_name: "live",
            id: "101".to_string(),
            input_override: None,
            target_override: None,
        }],
    };
    let skipped = Arc::new(AtomicUsize::new(1));
    let counter = Arc::clone(&skipped);
    let mut opener = move |_input: Arc<ConfigInput>, _cluster: XtreamCluster| {
        std::future::ready(Some(super::HiddenHeaderStream::new(
            <_ as futures::StreamExt>::boxed(futures::stream::iter(vec![Ok(hidden_header(
                "101",
                "Hidden One",
                "News",
            ))])),
            Some(Arc::clone(&counter)),
        )))
    };
    let (rows, complete, _unresolved) =
        resolve_hidden_rows(vec![group], XtreamCluster::Live, &aliases_for(HIDDEN_INPUT, InputType::M3u), &mut opener)
            .await;
    assert_eq!(rows.len(), 1, "the found row is still served once");
    assert!(!complete, "a pass that skipped records must not be cached as complete");
}

#[tokio::test]
async fn hidden_target_managed_row_resolves_from_the_published_target_playlist() {
    let fixture = hidden_fixture();
    set_hidden(&fixture, "103", true).await;
    // The managed channel exists only in the published target
    // database; the raw input pass cannot resolve its hide.
    let managed = hidden_header("103", "Managed One", "News");
    let item = M3uPlaylistItem::from(&PlaylistItem { header: managed });
    let target_path =
        crate::repository::get_target_storage_path(&fixture.app_state.app_config.config.load(), HIDDEN_TARGET)
            .expect("target storage path");
    let db_path = crate::repository::m3u_get_file_path_for_db(&target_path);
    std::fs::create_dir_all(db_path.parent().expect("db parent")).expect("target dir");
    let mut tree = crate::repository::BPlusTree::<u32, M3uPlaylistItem>::new();
    tree.insert(103, item);
    tree.store(&db_path).expect("target db persists");

    let passes = Arc::new(AtomicUsize::new(0));
    let make_opener = |passes: Arc<AtomicUsize>| {
        move |_input: Arc<ConfigInput>, _cluster: XtreamCluster| {
            passes.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let items: Vec<Result<PlaylistItemHeader, TuliproxError>> =
                    vec![Ok(hidden_header("101", "Hidden One", "News"))];
                Some(super::HiddenHeaderStream::new(
                    <_ as futures::StreamExt>::boxed(futures::stream::iter(items)),
                    None,
                ))
            })
                as std::pin::Pin<Box<dyn std::future::Future<Output = Option<super::HiddenHeaderStream>> + Send>>
        }
    };
    let filter = no_filter();
    let mut opener = make_opener(Arc::clone(&passes));
    let rows = hidden_overlay_items_with_opener(
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &filter,
        &[ItemField::Name],
        &mut opener,
        &std::collections::HashSet::new(),
    )
    .await;
    assert_eq!(hidden_row_names(&rows), vec!["Managed One"], "managed hidden row stays recoverable");
    // Target-resolved rows are not cached under the input fingerprint.
    let mut opener = make_opener(Arc::clone(&passes));
    let rows = hidden_overlay_items_with_opener(
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &filter,
        &[ItemField::Name],
        &mut opener,
        &std::collections::HashSet::new(),
    )
    .await;
    assert_eq!(hidden_row_names(&rows), vec!["Managed One"]);
    assert_eq!(passes.load(Ordering::SeqCst), 2, "uncached target fallback rescans");
}

#[tokio::test]
async fn hidden_overlay_ignores_a_disabled_parent_input() {
    let fixture = hidden_fixture();
    set_hidden(&fixture, "101", true).await;
    let disabled =
        Arc::new(ConfigInput { enabled: false, ..(*fixture.app_state.app_config.sources.load().inputs[0]).clone() });
    let inputs = vec![disabled];
    fixture.app_state.app_config.sources.store(Arc::new(SourcesConfig {
        group_lookup: shared::model::provider_saturation::build_group_lookup(&inputs),
        inputs,
        sources: vec![ConfigSource { inputs: vec![HIDDEN_INPUT.intern()], targets: vec![fixture.target.clone()] }],
        ..SourcesConfig::default()
    }));
    let records = Arc::new(vec![hidden_header("101", "Hidden One", "News")]);
    let passes = Arc::new(AtomicUsize::new(0));
    let mut opener = counting_opener(records, Arc::clone(&passes), Arc::new(AtomicUsize::new(0)));
    let (rows, _) =
        hidden_overlay_rows_with_opener(&fixture.app_state, &fixture.target, XtreamCluster::Live, &mut opener).await;
    assert_eq!(rows.len(), 0, "a disabled input contributes no hidden rows");
    assert_eq!(passes.load(Ordering::SeqCst), 0, "a disabled input is never scanned");
}

#[tokio::test]
async fn hidden_overlay_keeps_input_hides_when_the_target_file_is_malformed() {
    let fixture = hidden_fixture();
    set_hidden(&fixture, "101", true).await;
    let target_path = fixture
        .app_state
        .override_repository()
        .file_path(&OverrideScope::Target(HIDDEN_TARGET.to_string()))
        .expect("target override path");
    if let Some(parent) = target_path.parent() {
        std::fs::create_dir_all(parent).expect("override dir");
    }
    std::fs::write(&target_path, "schema_version: [unclosed\n").expect("malformed target written");

    let records = Arc::new(vec![hidden_header("101", "Hidden One", "News")]);
    let mut opener = counting_opener(records, Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (rows, _) =
        hidden_overlay_rows_with_opener(&fixture.app_state, &fixture.target, XtreamCluster::Live, &mut opener).await;
    assert_eq!(rows.len(), 1, "input hides survive a malformed target layer");
    assert_eq!(rows[0].override_id(&aliases_for(HIDDEN_INPUT, InputType::M3u)).as_deref(), Some("101"));
}

#[tokio::test]
async fn hidden_overlay_collects_target_hides_under_an_alias_section() {
    let fixture = hidden_fixture();
    let aliased = Arc::new(ConfigInput {
        aliases: Some(vec![crate::model::ConfigInputAlias {
            id: 9,
            name: "input-a-alias".intern(),
            url: "http://provider.example:8080".to_string(),
            username: None,
            password: None,
            priority: 0,
            max_connections: 0,
            exp_date: None,
            enabled: true,
            stalker: None,
            account_disabled_reason: None,
        }]),
        ..(*fixture.app_state.app_config.sources.load().inputs[0]).clone()
    });
    let inputs = vec![aliased];
    fixture.app_state.app_config.sources.store(Arc::new(SourcesConfig {
        group_lookup: shared::model::provider_saturation::build_group_lookup(&inputs),
        inputs,
        sources: vec![ConfigSource { inputs: vec![HIDDEN_INPUT.intern()], targets: vec![fixture.target.clone()] }],
        ..SourcesConfig::default()
    }));
    let target_path = fixture
        .app_state
        .override_repository()
        .file_path(&OverrideScope::Target(HIDDEN_TARGET.to_string()))
        .expect("target override path");
    if let Some(parent) = target_path.parent() {
        std::fs::create_dir_all(parent).expect("override dir");
    }
    std::fs::write(
        &target_path,
        "schema_version: 1\ninputs:\n  input-a-alias:\n    live:\n      \"101\":\n        hidden: true\n",
    )
    .expect("target override written");

    let records = Arc::new(vec![hidden_header("101", "Hidden One", "News")]);
    let mut opener = counting_opener(records, Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (rows, _) =
        hidden_overlay_rows_with_opener(&fixture.app_state, &fixture.target, XtreamCluster::Live, &mut opener).await;
    assert_eq!(rows.len(), 1, "an alias-named target section hides under its parent");
}

#[tokio::test]
async fn hidden_overlay_trailing_error_after_all_found_is_cached() {
    let fixture = hidden_fixture();
    set_hidden(&fixture, "101", true).await;
    let passes = Arc::new(AtomicUsize::new(0));
    let records = Arc::new(vec![hidden_header("101", "Hidden One", "News")]);
    let make_opener = |passes: Arc<AtomicUsize>| {
        let records = Arc::clone(&records);
        move |_input: Arc<ConfigInput>, _cluster: XtreamCluster| {
            passes.fetch_add(1, Ordering::SeqCst);
            let items: Vec<Result<PlaylistItemHeader, TuliproxError>> =
                vec![Ok(records[0].clone()), Err(TuliproxError::RepositoryM3u("corrupt trailing record".to_string()))];
            std::future::ready(Some(super::HiddenHeaderStream::new(
                <_ as futures::StreamExt>::boxed(futures::stream::iter(items)),
                None,
            )))
        }
    };
    let mut opener = make_opener(Arc::clone(&passes));

    let rows = hidden_overlay_items_with_opener(
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &no_filter(),
        &[ItemField::Name],
        &mut opener,
        &std::collections::HashSet::new(),
    )
    .await;
    assert_eq!(hidden_row_names(&rows), vec!["Hidden One"]);
    assert_eq!(fixture.app_state.hidden_overlay_cache_len(), 1, "all wanted ids resolved before the corrupt record");

    let rows = hidden_overlay_items_with_opener(
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &no_filter(),
        &[ItemField::Name],
        &mut opener,
        &std::collections::HashSet::new(),
    )
    .await;
    assert_eq!(hidden_row_names(&rows), vec!["Hidden One"]);
    assert_eq!(passes.load(Ordering::SeqCst), 1, "the cached rows serve without a second pass");
}

#[tokio::test]
async fn hidden_overlay_missing_input_stream_is_not_cached() {
    let fixture = hidden_fixture();
    set_hidden(&fixture, "101", true).await;
    let passes = Arc::new(AtomicUsize::new(0));
    let records = Arc::new(vec![hidden_header("101", "Hidden One", "News")]);
    let make_opener = |passes: Arc<AtomicUsize>| {
        let records = Arc::clone(&records);
        move |_input: Arc<ConfigInput>, _cluster: XtreamCluster| {
            let pass = passes.fetch_add(1, Ordering::SeqCst);
            let items: Vec<Result<PlaylistItemHeader, TuliproxError>> = records.iter().cloned().map(Ok).collect();
            std::future::ready(if pass == 0 {
                None
            } else {
                Some(super::HiddenHeaderStream::new(
                    <_ as futures::StreamExt>::boxed(futures::stream::iter(items)),
                    None,
                ))
            })
        }
    };
    let mut opener = make_opener(Arc::clone(&passes));
    let filter = no_filter();

    let rows = hidden_overlay_items_with_opener(
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &filter,
        &[ItemField::Name],
        &mut opener,
        &std::collections::HashSet::new(),
    )
    .await;
    assert_eq!(rows.len(), 0, "a missing input stream resolves nothing");
    assert_eq!(fixture.app_state.hidden_overlay_cache_len(), 0, "a missed group must not be cached");

    let rows = hidden_overlay_items_with_opener(
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &filter,
        &[ItemField::Name],
        &mut opener,
        &std::collections::HashSet::new(),
    )
    .await;
    assert_eq!(hidden_row_names(&rows), vec!["Hidden One"]);
    assert_eq!(passes.load(Ordering::SeqCst), 2, "the retry opens the input again");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn hidden_overlay_waiter_uses_fingerprint_from_after_the_gate_wait() {
    let fixture = hidden_fixture();
    set_hidden(&fixture, "101", true).await;
    let records =
        Arc::new(vec![hidden_header("101", "Hidden One", "News"), hidden_header("102", "Hidden Two", "Sport")]);
    let passes = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Notify::new());

    let make_opener = |passes: Arc<AtomicUsize>, release: Arc<tokio::sync::Notify>| {
        let records = Arc::clone(&records);
        move |_input: Arc<ConfigInput>, _cluster: XtreamCluster| {
            let pass = passes.fetch_add(1, Ordering::SeqCst);
            let records = Arc::clone(&records);
            let release = Arc::clone(&release);
            Box::pin(async move {
                if pass == 0 {
                    release.notified().await;
                }
                let items: Vec<Result<PlaylistItemHeader, TuliproxError>> = records.iter().cloned().map(Ok).collect();
                Some(super::HiddenHeaderStream::new(
                    <_ as futures::StreamExt>::boxed(futures::stream::iter(items)),
                    None,
                ))
            })
                as std::pin::Pin<Box<dyn std::future::Future<Output = Option<super::HiddenHeaderStream>> + Send>>
        }
    };

    let spawn_call = |fixture_state: Arc<AppState>, target: Arc<ConfigTarget>, opener| {
        tokio::spawn(async move {
            let filter = no_filter();
            let mut opener = opener;
            hidden_overlay_items_with_opener(
                &fixture_state,
                &target,
                XtreamCluster::Live,
                &filter,
                &[ItemField::Name],
                &mut opener,
                &std::collections::HashSet::new(),
            )
            .await
        })
    };

    let first = spawn_call(
        Arc::clone(&fixture.app_state),
        Arc::clone(&fixture.target),
        make_opener(Arc::clone(&passes), Arc::clone(&release)),
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while passes.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first resolve reaches the opener");
    // Arm the pre-gate checkpoint: the second caller signals after
    // reading its pre-wait fingerprint but before acquiring the
    // gate, so the edit below lands in exactly the window the
    // post-gate recheck must cover. A caller that skipped the
    // recheck would serve the pre-edit fingerprint here.
    let pre_gate = super::arm_pre_gate(&fixture.target.name);
    let second = {
        let fixture_state = Arc::clone(&fixture.app_state);
        let target = Arc::clone(&fixture.target);
        let mut opener = make_opener(Arc::clone(&passes), Arc::clone(&release));
        tokio::spawn(async move {
            let filter = no_filter();
            hidden_overlay_items_with_opener(
                &fixture_state,
                &target,
                XtreamCluster::Live,
                &filter,
                &[ItemField::Name],
                &mut opener,
                &std::collections::HashSet::new(),
            )
            .await
        })
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), super::PRE_GATE_REACHED.notified())
        .await
        .expect("second resolve reaches the pre-gate checkpoint");
    // Hide a second item while the second resolve waits on the gate: its
    // pre-wait fingerprint no longer describes the override files.
    set_hidden(&fixture, "102", true).await;
    drop(pre_gate);
    release.notify_waiters();
    let first_rows = tokio::time::timeout(std::time::Duration::from_secs(5), first)
        .await
        .expect("first resolve finished in time")
        .expect("first resolve finished");
    let second_rows = tokio::time::timeout(std::time::Duration::from_secs(5), second)
        .await
        .expect("second resolve finished in time")
        .expect("second resolve finished");
    assert_eq!(hidden_row_names(&first_rows), vec!["Hidden One"]);
    assert_eq!(
        hidden_row_names(&second_rows),
        vec!["Hidden One", "Hidden Two"],
        "the waiter resolves the edited overrides"
    );
    assert_eq!(passes.load(Ordering::SeqCst), 2, "the waiter takes its own pass for the new fingerprint");

    // The waiter cached its result under the refreshed fingerprint: a
    // third request returns both rows without another input pass.
    let mut third_opener = make_opener(Arc::clone(&passes), Arc::clone(&release));
    let third_rows = hidden_overlay_items_with_opener(
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &no_filter(),
        &[ItemField::Name],
        &mut third_opener,
        &std::collections::HashSet::new(),
    )
    .await;
    assert_eq!(hidden_row_names(&third_rows), vec!["Hidden One", "Hidden Two"], "third request serves the cache");
    assert_eq!(passes.load(Ordering::SeqCst), 2, "third request must not scan the input again");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn hidden_stalker_channel_resolves_from_persisted_records() {
    use shared::model::{StalkerPlaylistItem, StalkerStreamKind};

    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().to_path_buf();
    let config_dir = root.join("config");
    let storage_dir = root.join("storage");
    let backup_dir = root.join("backup");
    for path in [&config_dir, &storage_dir, &backup_dir] {
        std::fs::create_dir_all(path).expect("fixture dir");
    }
    let config = Config {
        storage_dir: storage_dir.to_string_lossy().into_owned(),
        backup_dir: Some(backup_dir.to_string_lossy().into_owned()),
        ..Config::default()
    };
    let app_state = create_test_app_state(config);
    app_state.app_config.paths.store(Arc::new(ConfigPaths {
        home_path: String::new(),
        config_path: config_dir.to_string_lossy().into_owned(),
        storage_path: storage_dir.to_string_lossy().into_owned(),
        config_file_path: String::new(),
        sources_file_path: String::new(),
        mapping_file_path: None,
        mapping_files_used: None,
        template_file_path: None,
        template_files_used: None,
        failover_file_path: None,
        api_proxy_file_path: String::new(),
        custom_stream_response_path: None,
    }));
    let input = Arc::new(ConfigInput {
        id: 1,
        enabled: true,
        name: "stalker-input".intern(),
        input_type: InputType::Stalker,
        url: "http://portal.example/stalker_portal/server/".to_string(),
        username: Some("portal-user".to_string()),
        password: Some("portal-pass".to_string()),
        stalker: Some(tuliprox_core::model::StalkerInputConfig::default()),
        ..ConfigInput::default()
    });
    let target = Arc::new(ConfigTarget {
        managed_channels: Vec::new(),
        curation: None,
        id: 1,
        enabled: true,
        name: HIDDEN_TARGET.to_string(),
        options: Some(ConfigTargetOptions::default()),
        sort: None,
        filter: Filter::default().into(),
        output: vec![TargetOutput::M3u(M3uTargetOutput {
            filename: None,
            include_type_in_url: false,
            mask_redirect_url: false,
            filter: None,
        })],
        rename: None,
        mapping_ids: None,
        mapping: Arc::new(ArcSwapOption::new(None)),
        favourites: None,
        processing_order: ProcessingOrder::default(),
        execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
        watch: None,
        use_memory_cache: false,
    });
    let inputs = vec![Arc::clone(&input)];
    app_state.app_config.sources.store(Arc::new(SourcesConfig {
        group_lookup: shared::model::provider_saturation::build_group_lookup(&inputs),
        inputs,
        sources: vec![ConfigSource { inputs: vec!["stalker-input".intern()], targets: vec![Arc::clone(&target)] }],
        ..SourcesConfig::default()
    }));

    // Persist one live record in generation files and point the
    // active manifest at them, as a finished portal refresh leaves
    // them behind.
    let portal_url = input.resolve_url(&input.url).expect("portal url").into_owned();
    let identity = input.stalker.as_ref().expect("stalker config").identity_fingerprint(&portal_url);
    let input_root = tuliprox_repository::get_input_storage_path(&input.name, &storage_dir.to_string_lossy())
        .await
        .expect("input root");
    let stalker_path = tuliprox_repository::get_stalker_storage_path(&input_root);
    std::fs::create_dir_all(&stalker_path).expect("stalker dir");
    let item = StalkerPlaylistItem {
        stream_id: 42,
        name: "Hidden Stalker".intern(),
        category_name: "News".intern(),
        stream_url: "http://portal.example/live/42".intern(),
        stream_kind: StalkerStreamKind::Live,
        ..StalkerPlaylistItem::default()
    };
    let persisted = tuliprox_repository::persist_stalker_items(
        &app_state.app_config,
        &stalker_path,
        StalkerStreamKind::Live,
        std::slice::from_ref(&item),
    )
    .await
    .expect("persist stalker item");
    assert_eq!(persisted, 1);
    let mut manifest = tuliprox_repository::stalker_generation_repository::StalkerActiveManifest::empty(identity);
    manifest.live = Some(tuliprox_repository::stalker_generation_repository::ClusterFiles {
        generation: 1,
        data: tuliprox_repository::get_stalker_file_path(&stalker_path, StalkerStreamKind::Live),
    });
    tuliprox_repository::stalker_generation_repository::save_active_manifest(&stalker_path, &manifest)
        .await
        .expect("save manifest");

    // Hide the channel; a rebuild would drop it from the published
    // playlist, so the overlay must resolve it from the records.
    let scope = OverrideScope::Input("stalker-input".to_string());
    let repository = app_state.override_repository();
    let revision = repository.revision(&scope).await.expect("current revision");
    repository
        .apply_patches(
            &scope,
            &revision,
            vec![OverridePatchItem {
                kind: OverrideItemKind::Live,
                input: None,
                id: "42".to_string(),
                patch: ItemOverridePatch { hidden: Some(OverrideFieldOp::Set(true)), ..Default::default() },
                hint: String::new(),
            }],
        )
        .await
        .expect("hidden override applies");

    let mut opener = production_hidden_opener(&app_state);
    let rows = hidden_overlay_items_with_opener(
        &app_state,
        &target,
        XtreamCluster::Live,
        &no_filter(),
        &[ItemField::Name],
        &mut opener,
        &std::collections::HashSet::new(),
    )
    .await;
    assert_eq!(hidden_row_names(&rows), vec!["Hidden Stalker"]);
}

struct StalkerHiddenSetup {
    _dir: tempfile::TempDir,
    app_state: Arc<AppState>,
    target: Arc<ConfigTarget>,
    input: Arc<ConfigInput>,
    data_file: std::path::PathBuf,
}

#[allow(clippy::too_many_lines)]
async fn stalker_hidden_setup() -> StalkerHiddenSetup {
    use shared::model::{StalkerPlaylistItem, StalkerStreamKind};

    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().to_path_buf();
    let config_dir = root.join("config");
    let storage_dir = root.join("storage");
    let backup_dir = root.join("backup");
    for path in [&config_dir, &storage_dir, &backup_dir] {
        std::fs::create_dir_all(path).expect("fixture dir");
    }
    let config = Config {
        storage_dir: storage_dir.to_string_lossy().into_owned(),
        backup_dir: Some(backup_dir.to_string_lossy().into_owned()),
        ..Config::default()
    };
    let app_state = create_test_app_state(config);
    app_state.app_config.paths.store(Arc::new(ConfigPaths {
        home_path: String::new(),
        config_path: config_dir.to_string_lossy().into_owned(),
        storage_path: storage_dir.to_string_lossy().into_owned(),
        config_file_path: String::new(),
        sources_file_path: String::new(),
        mapping_file_path: None,
        mapping_files_used: None,
        template_file_path: None,
        template_files_used: None,
        failover_file_path: None,
        api_proxy_file_path: String::new(),
        custom_stream_response_path: None,
    }));
    let input = Arc::new(ConfigInput {
        id: 1,
        enabled: true,
        name: "stalker-input".intern(),
        input_type: InputType::Stalker,
        url: "http://portal.example/stalker_portal/server/".to_string(),
        username: Some("portal-user".to_string()),
        password: Some("portal-pass".to_string()),
        stalker: Some(tuliprox_core::model::StalkerInputConfig::default()),
        ..ConfigInput::default()
    });
    let target = Arc::new(ConfigTarget {
        managed_channels: Vec::new(),
        curation: None,
        id: 1,
        enabled: true,
        name: HIDDEN_TARGET.to_string(),
        options: Some(ConfigTargetOptions::default()),
        sort: None,
        filter: Filter::default().into(),
        output: vec![TargetOutput::M3u(M3uTargetOutput {
            filename: None,
            include_type_in_url: false,
            mask_redirect_url: false,
            filter: None,
        })],
        rename: None,
        mapping_ids: None,
        mapping: Arc::new(ArcSwapOption::new(None)),
        favourites: None,
        processing_order: ProcessingOrder::default(),
        execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
        watch: None,
        use_memory_cache: false,
    });
    let inputs = vec![Arc::clone(&input)];
    app_state.app_config.sources.store(Arc::new(SourcesConfig {
        group_lookup: shared::model::provider_saturation::build_group_lookup(&inputs),
        inputs,
        sources: vec![ConfigSource { inputs: vec!["stalker-input".intern()], targets: vec![Arc::clone(&target)] }],
        ..SourcesConfig::default()
    }));

    let portal_url = input.resolve_url(&input.url).expect("portal url").into_owned();
    let identity = input.stalker.as_ref().expect("stalker config").identity_fingerprint(&portal_url);
    let input_root = tuliprox_repository::get_input_storage_path(&input.name, &storage_dir.to_string_lossy())
        .await
        .expect("input root");
    let stalker_path = tuliprox_repository::get_stalker_storage_path(&input_root);
    std::fs::create_dir_all(&stalker_path).expect("stalker dir");
    let item = StalkerPlaylistItem {
        stream_id: 42,
        name: "Hidden Stalker".intern(),
        category_name: "News".intern(),
        stream_url: "http://portal.example/live/42".intern(),
        stream_kind: StalkerStreamKind::Live,
        ..StalkerPlaylistItem::default()
    };
    tuliprox_repository::persist_stalker_items(
        &app_state.app_config,
        &stalker_path,
        StalkerStreamKind::Live,
        std::slice::from_ref(&item),
    )
    .await
    .expect("persist stalker item");
    let data_file = tuliprox_repository::get_stalker_file_path(&stalker_path, StalkerStreamKind::Live);
    let mut manifest = tuliprox_repository::stalker_generation_repository::StalkerActiveManifest::empty(identity);
    manifest.live = Some(tuliprox_repository::stalker_generation_repository::ClusterFiles {
        generation: 1,
        data: data_file.clone(),
    });
    tuliprox_repository::stalker_generation_repository::save_active_manifest(&stalker_path, &manifest)
        .await
        .expect("save manifest");

    let scope = OverrideScope::Input("stalker-input".to_string());
    let repository = app_state.override_repository();
    let revision = repository.revision(&scope).await.expect("current revision");
    repository
        .apply_patches(
            &scope,
            &revision,
            vec![OverridePatchItem {
                kind: OverrideItemKind::Live,
                input: None,
                id: "42".to_string(),
                patch: ItemOverridePatch { hidden: Some(OverrideFieldOp::Set(true)), ..Default::default() },
                hint: String::new(),
            }],
        )
        .await
        .expect("hidden override applies");

    StalkerHiddenSetup { _dir: dir, app_state, target, input, data_file }
}

async fn stalker_hidden_rows(setup: &StalkerHiddenSetup) -> Vec<String> {
    let mut opener = production_hidden_opener(&setup.app_state);
    let rows = hidden_overlay_items_with_opener(
        &setup.app_state,
        &setup.target,
        XtreamCluster::Live,
        &no_filter(),
        &[ItemField::Name],
        &mut opener,
        &std::collections::HashSet::new(),
    )
    .await;
    hidden_row_names(&rows)
}

#[tokio::test]
async fn missing_stalker_generation_is_not_cached_as_empty() {
    let setup = stalker_hidden_setup().await;
    let bytes = std::fs::read(&setup.data_file).expect("generation bytes");
    std::fs::remove_file(&setup.data_file).expect("remove generation file");

    assert_eq!(stalker_hidden_rows(&setup).await, Vec::<String>::new(), "missing generation resolves nothing");

    // Restoring the file at the same path (manifest untouched) must
    // let the next request resolve the channel again.
    std::fs::write(&setup.data_file, bytes).expect("restore generation file");
    assert_eq!(stalker_hidden_rows(&setup).await, vec!["Hidden Stalker".to_string()]);
}

#[tokio::test]
async fn stalker_portal_change_invalidates_cached_hidden_rows() {
    let setup = stalker_hidden_setup().await;
    assert_eq!(stalker_hidden_rows(&setup).await, vec!["Hidden Stalker".to_string()]);

    let moved_input = Arc::new(ConfigInput {
        url: "http://other-portal.example/stalker_portal/server/".to_string(),
        ..(*setup.input).clone()
    });
    let inputs = vec![Arc::clone(&moved_input)];
    setup.app_state.app_config.sources.store(Arc::new(SourcesConfig {
        group_lookup: shared::model::provider_saturation::build_group_lookup(&inputs),
        inputs,
        sources: vec![ConfigSource {
            inputs: vec!["stalker-input".intern()],
            targets: vec![Arc::clone(&setup.target)],
        }],
        ..SourcesConfig::default()
    }));

    assert_eq!(
        stalker_hidden_rows(&setup).await,
        Vec::<String>::new(),
        "rows of the old portal must not survive a portal change"
    );
}

/// Stored target rows 201/202 plus hidden input rows 101/102 that
/// only the input database can resolve.
async fn stored_and_hidden_fixture() -> HiddenFixture {
    let fixture = hidden_fixture();
    set_hidden(&fixture, "101", true).await;
    set_hidden(&fixture, "102", true).await;
    let storage_dir = fixture.app_state.app_config.config.load().storage_dir.clone();
    let input_root = crate::repository::build_input_storage_path(HIDDEN_INPUT, &storage_dir);
    let input_id: Arc<str> = Arc::from(HIDDEN_INPUT);
    let input_db = crate::repository::get_input_m3u_playlist_file_path(&input_root, &input_id);
    std::fs::create_dir_all(input_db.parent().expect("input db parent")).expect("input dir");
    let channels: Vec<PlaylistItem> = [(101, "Hidden One"), (102, "Hidden Two")]
        .iter()
        .map(|(id, name)| PlaylistItem { header: hidden_header(&id.to_string(), name, "News") })
        .collect();
    crate::repository::persist_input_m3u_playlist(
        &fixture.app_state.app_config,
        &input_db,
        &[shared::model::PlaylistGroup {
            id: 1,
            title: "News".intern(),
            channels,
            xtream_cluster: XtreamCluster::Live,
        }],
    )
    .await
    .expect("input db persists");

    let target_path =
        crate::repository::get_target_storage_path(&fixture.app_state.app_config.config.load(), HIDDEN_TARGET)
            .expect("target storage path");
    let target_db = crate::repository::m3u_get_file_path_for_db(&target_path);
    std::fs::create_dir_all(target_db.parent().expect("target db parent")).expect("target dir");
    let mut target_tree = crate::repository::BPlusTree::<u32, M3uPlaylistItem>::new();
    for (id, name) in [(201, "Stored One"), (202, "Stored Two")] {
        let header = hidden_header(&id.to_string(), name, "News");
        target_tree.insert(id, M3uPlaylistItem::from(&PlaylistItem { header }));
    }
    target_tree.store(&target_db).expect("target db persists");
    fixture
}

#[tokio::test]
async fn stored_page_opens_only_after_hidden_resolution_cached_its_rows() {
    let fixture = stored_and_hidden_fixture().await;
    let cache_seen_at_open = Arc::new(AtomicBool::new(false));
    let page = finish_target_page(
        {
            let app_state = Arc::clone(&fixture.app_state);
            let target = Arc::clone(&fixture.target);
            let seen = Arc::clone(&cache_seen_at_open);
            move || {
                let app_state = Arc::clone(&app_state);
                let target = Arc::clone(&target);
                let seen = Arc::clone(&seen);
                async move {
                    // Opening the stored stream is the first lock on
                    // the target database: by then the hidden resolve
                    // must have run and cached its rows, otherwise a
                    // fallback reopen would queue behind this stream.
                    let (parents, aliases, inputs_by_parent) = hidden_parents(&app_state, &target);
                    let fingerprint = hidden_fingerprint(
                        &app_state,
                        &target,
                        XtreamCluster::Live,
                        &parents,
                        &inputs_by_parent,
                        &aliases,
                    )
                    .await;
                    let key = HiddenOverlayKey { target: target.name.clone(), cluster: XtreamCluster::Live };
                    seen.store(app_state.hidden_overlay_cached(&key, &fingerprint).is_some(), Ordering::SeqCst);
                    crate::repository::iter_raw_m3u_target_playlist(
                        &app_state.app_config,
                        &target,
                        Some(XtreamCluster::Live),
                    )
                    .await
                }
            }
        },
        true,
        |record: &M3uPlaylistItem| visible_in_target_listing(XtreamCluster::Live, record),
        &fixture.app_state,
        &fixture.target,
        XtreamCluster::Live,
        &no_filter(),
        &[ItemField::Name],
        PageWindow::resolve(None, Some(1), 50, 500),
    )
    .await
    .expect("target page")
    .expect("stored page exists");
    assert!(cache_seen_at_open.load(Ordering::SeqCst), "hidden rows are resolved before the stored stream opens");
    assert_eq!(hidden_row_names(&page.items), vec!["Stored One"]);
    assert_eq!(page.total_matched, 4);
}

#[tokio::test]
async fn hidden_rows_project_only_inside_the_requested_window() {
    let fixture = stored_and_hidden_fixture().await;
    let run = |offset: u32| {
        let fixture_state = Arc::clone(&fixture.app_state);
        let target = Arc::clone(&fixture.target);
        async move {
            finish_target_page(
                {
                    let app_config = Arc::clone(&fixture_state.app_config);
                    let target = Arc::clone(&target);
                    move || {
                        let app_config = Arc::clone(&app_config);
                        let target = Arc::clone(&target);
                        async move {
                            crate::repository::iter_raw_m3u_target_playlist(
                                &app_config,
                                &target,
                                Some(XtreamCluster::Live),
                            )
                            .await
                        }
                    }
                },
                true,
                |record: &M3uPlaylistItem| visible_in_target_listing(XtreamCluster::Live, record),
                &fixture_state,
                &target,
                XtreamCluster::Live,
                &no_filter(),
                &[ItemField::Name],
                PageWindow::resolve(Some(offset), Some(1), 50, 500),
            )
            .await
            .expect("target page")
            .expect("stored page exists")
        }
    };

    let first = run(0).await;
    assert_eq!(hidden_row_names(&first.items), vec!["Stored One"], "the stored row fills the first window");
    assert_eq!(first.total_matched, 4, "every hidden match still counts toward the total");

    let third = run(2).await;
    assert_eq!(
        hidden_row_names(&third.items),
        vec!["Hidden One"],
        "the window past the stored rows projects the hidden row"
    );
    assert_eq!(third.total_matched, 4);
}
