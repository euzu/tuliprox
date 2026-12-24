//! Read-only inspection of the stored playlist databases: `GET /playlist/sources` and `GET /playlist/items`.
//!
//! Only data that is already persisted is read; no provider is contacted. The playback `url` of a record is never
//! returned: provider URLs carry credentials in their path, which no redaction downstream can recognize.

use super::{
    epg_inspect::load_epg_keys,
    inspect_common::{
        non_empty, parse_enum_list, query_enum, respond, CaseInsensitiveNeedle, InspectError, PageWindow,
        DEFAULT_PAGE_LIMIT, MAX_PAGE_LIMIT,
    },
    recording::find_target_by_name,
};
use crate::{
    api::{
        endpoints::{extract_form_query::FormQuery, xmltv_api::get_epg_path_for_target_by_type},
        model::{AppState, EpgKeySet, HiddenInputFingerprint, HiddenOverlayFingerprint, HiddenOverlayKey},
    },
    model::{ConfigInput, ConfigTarget},
    repository::{
        get_input_m3u_playlist_file_path, get_input_media_server_playlist_file_path, get_input_storage_path,
        iter_raw_m3u_input_playlist, iter_raw_m3u_target_playlist, iter_raw_playlist, iter_raw_xtream_input_playlist,
        iter_raw_xtream_target_playlist, xtream_get_file_path, LockedReceiverStream, OverrideParseResult,
        OverrideScope, Xtream,
    },
    utils::{with_folded_epg_id, EpgIdOutputCase},
};
use axum::{extract::State, response::IntoResponse};
use log::error;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use shared::{
    error::TuliproxError,
    model::{
        FieldDelta, InputOverrideSections, InputType, ItemOverride, M3uPlaylistItem, OverrideItemKind, PlaylistItem,
        PlaylistItemHeader, PlaylistItemType, StreamProperties, TargetType, UUIDType, XtreamCluster,
        XtreamPlaylistItem,
    },
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    ops::ControlFlow,
    pin::Pin,
    sync::Arc,
    time::UNIX_EPOCH,
};
use tokio_stream::StreamExt;
use tuliprox_core::model::{apply_override, override_key_for, AppConfig, InputAliasMap, ProxyUserCredentials};

query_enum! {
    /// Record fields a client can project with `fields`.
    pub(in crate::api::endpoints) enum ItemField {
        VirtualId => "virtual_id",
        ProviderId => "provider_id",
        OverrideId => "override_id",
        Name => "name",
        Title => "title",
        Group => "group",
        ItemType => "item_type",
        Cluster => "cluster",
        EpgChannelId => "epg_channel_id",
        CategoryId => "category_id",
        ChannelNo => "channel_no",
        Logo => "logo",
        LogoSmall => "logo_small",
        ParentCode => "parent_code",
        Rec => "rec",
        InputName => "input_name",
        InputStreamId => "input_stream_id",
        SourceOrdinal => "source_ordinal",
        AdditionalProperties => "additional_properties",
        EpgStatus => "epg_status",
    }
}

query_enum! {
    /// Text fields `search` is matched against.
    pub(in crate::api::endpoints) enum ItemSearchField {
        Name => "name",
        Title => "title",
        Group => "group",
        EpgChannelId => "epg_channel_id",
        ProviderId => "provider_id",
        OverrideId => "override_id",
        InputName => "input_name",
    }
}

query_enum! {
    /// How a playlist item's `epg_channel_id` relates to the target's EPG database.
    pub(in crate::api::endpoints) enum EpgStatus {
        MissingId => "missing_id",
        Unmatched => "unmatched",
        Matched => "matched",
    }
}

/// Fields returned when `fields` is not given. `epg_status` is opt-in.
pub(in crate::api::endpoints) const DEFAULT_ITEM_FIELDS: &[ItemField] = &[
    ItemField::VirtualId,
    ItemField::ProviderId,
    ItemField::Name,
    ItemField::Title,
    ItemField::Group,
    ItemField::ItemType,
    ItemField::Cluster,
    ItemField::EpgChannelId,
    ItemField::CategoryId,
    ItemField::ChannelNo,
];

/// Fields `search` covers when `search_field` is not given.
pub(in crate::api::endpoints) const DEFAULT_SEARCH_FIELDS: &[ItemSearchField] =
    &[ItemSearchField::Name, ItemSearchField::Title, ItemSearchField::Group];

/// Playlist cluster as named on the wire.
const fn cluster_name(cluster: XtreamCluster) -> &'static str {
    match cluster {
        XtreamCluster::Live => "live",
        XtreamCluster::Video => "video",
        XtreamCluster::Series => "series",
    }
}

fn parse_cluster(value: Option<&str>) -> Result<XtreamCluster, InspectError> {
    match value.map(str::trim) {
        Some("live") => Ok(XtreamCluster::Live),
        Some("video") => Ok(XtreamCluster::Video),
        Some("series") => Ok(XtreamCluster::Series),
        Some("") | None => Err(InspectError::bad_request("Missing cluster; allowed values: live, video, series")),
        Some(other) => {
            let shown: String = other.chars().take(64).collect();
            Err(InspectError::bad_request(format!("Unknown cluster '{shown}'; allowed values: live, video, series")))
        }
    }
}

/// A stored playlist record, normalized across the Xtream and M3U representations.
///
/// Implementors only map their own field layout onto these accessors; filtering and projection are written once
/// against the trait.
pub(in crate::api::endpoints) trait StoredPlaylistRecord {
    fn virtual_id(&self) -> u32;
    fn provider_id(&self) -> Cow<'_, str>;
    /// Runs `visit` on the provider id without allocating; the search path calls it for every scanned record.
    fn with_provider_id<T>(&self, visit: impl FnOnce(&str) -> T) -> T;
    /// The id this item's overrides are filed under (`override_key` of the record's identity), `None` when the
    /// item has no id or its input is not part of `aliases`. Costly, so only the projection and search ask for it.
    fn override_id(&self, aliases: &InputAliasMap) -> Option<Arc<str>>;
    fn name(&self) -> &str;
    fn title(&self) -> &str;
    fn group(&self) -> &str;
    fn logo(&self) -> &str;
    fn logo_small(&self) -> &str;
    fn parent_code(&self) -> &str;
    fn rec(&self) -> &str;
    fn input_name(&self) -> &str;
    fn input_stream_id(&self) -> &str;
    fn epg_channel_id(&self) -> Option<&str>;
    fn item_type(&self) -> PlaylistItemType;
    fn cluster(&self) -> XtreamCluster;
    fn category_id(&self) -> Option<u32>;
    fn channel_no(&self) -> u32;
    fn source_ordinal(&self) -> u32;
    fn time_shift(&self) -> Option<&str>;
    fn additional_properties(&self) -> Option<&StreamProperties>;
}

/// Accessors for the `Arc<str>` fields both record types share under the same name.
macro_rules! shared_str_accessors {
    ($($field:ident),+ $(,)?) => {
        $(fn $field(&self) -> &str { &self.$field })+
    };
}

impl StoredPlaylistRecord for XtreamPlaylistItem {
    shared_str_accessors!(name, title, group, logo, logo_small, parent_code, rec, input_name, input_stream_id);

    fn virtual_id(&self) -> u32 { self.virtual_id.get() }

    fn provider_id(&self) -> Cow<'_, str> { Cow::Owned(self.provider_id.to_string()) }

    fn with_provider_id<T>(&self, visit: impl FnOnce(&str) -> T) -> T { with_decimal(self.provider_id, visit) }

    fn override_id(&self, aliases: &InputAliasMap) -> Option<Arc<str>> {
        let id = self.override_source_id();
        override_key_for(&id, self.override_source_url(), &self.input_name, self.item_type, aliases).map(|key| key.id)
    }

    fn epg_channel_id(&self) -> Option<&str> { self.epg_channel_id.as_deref() }

    fn item_type(&self) -> PlaylistItemType { self.item_type }

    fn cluster(&self) -> XtreamCluster { self.xtream_cluster }

    fn category_id(&self) -> Option<u32> { Some(self.category_id) }

    fn channel_no(&self) -> u32 { self.channel_no }

    fn source_ordinal(&self) -> u32 { self.source_ordinal }

    fn time_shift(&self) -> Option<&str> { None }

    fn additional_properties(&self) -> Option<&StreamProperties> { self.additional_properties.as_ref() }
}

impl StoredPlaylistRecord for M3uPlaylistItem {
    shared_str_accessors!(name, title, group, logo, logo_small, parent_code, rec, input_name, input_stream_id);

    fn virtual_id(&self) -> u32 { self.virtual_id.get() }

    fn provider_id(&self) -> Cow<'_, str> { Cow::Borrowed(&self.provider_id) }

    fn with_provider_id<T>(&self, visit: impl FnOnce(&str) -> T) -> T { visit(&self.provider_id) }

    fn override_id(&self, aliases: &InputAliasMap) -> Option<Arc<str>> {
        let id = self.override_source_id();
        override_key_for(&id, self.override_source_url(), &self.input_name, self.item_type, aliases).map(|key| key.id)
    }

    fn epg_channel_id(&self) -> Option<&str> { self.epg_channel_id.as_deref() }

    fn item_type(&self) -> PlaylistItemType { self.item_type }

    fn cluster(&self) -> XtreamCluster { self.item_type.cluster() }

    fn category_id(&self) -> Option<u32> { None }

    fn channel_no(&self) -> u32 { self.chno }

    fn source_ordinal(&self) -> u32 { self.source_ordinal }

    fn time_shift(&self) -> Option<&str> { Some(&self.time_shift) }

    fn additional_properties(&self) -> Option<&StreamProperties> { self.additional_properties.as_ref() }
}

impl StoredPlaylistRecord for PlaylistItemHeader {
    shared_str_accessors!(name, title, group, logo, logo_small, parent_code, rec, input_name, input_stream_id);

    fn virtual_id(&self) -> u32 { self.virtual_id.get() }

    fn provider_id(&self) -> Cow<'_, str> { Cow::Borrowed(&self.id) }

    fn with_provider_id<T>(&self, visit: impl FnOnce(&str) -> T) -> T { visit(&self.id) }

    fn override_id(&self, aliases: &InputAliasMap) -> Option<Arc<str>> {
        let url = if self.input_url.is_empty() { &self.url } else { &self.input_url };
        // Like the record impls: the input stream id is the
        // override identity when present, because a rewritten
        // provider id (for example "0" for a url-hash M3U input)
        // does not name the source item the override file keys.
        let id = if self.input_stream_id.is_empty() { &self.id } else { &self.input_stream_id };
        override_key_for(id, url, &self.input_name, self.item_type, aliases).map(|key| key.id)
    }

    fn epg_channel_id(&self) -> Option<&str> { self.epg_channel_id.as_deref() }

    fn item_type(&self) -> PlaylistItemType { self.item_type }

    fn cluster(&self) -> XtreamCluster { self.xtream_cluster }

    fn category_id(&self) -> Option<u32> { Some(self.category_id) }

    fn channel_no(&self) -> u32 { self.chno }

    fn source_ordinal(&self) -> u32 { self.source_ordinal }

    fn time_shift(&self) -> Option<&str> { Some(&self.time_shift) }

    fn additional_properties(&self) -> Option<&StreamProperties> { self.additional_properties.as_ref() }
}

/// Runs `visit` on the decimal form of `value`, which is formatted into a stack buffer.
fn with_decimal<T>(value: u32, visit: impl FnOnce(&str) -> T) -> T {
    // `u32::MAX` has 10 decimal digits.
    let mut buffer = [b'0'; 10];
    let mut rest = value;
    let mut digits = 0_usize;
    for slot in buffer.iter_mut().rev() {
        *slot = b'0' + u8::try_from(rest % 10).unwrap_or_default();
        rest /= 10;
        digits += 1;
        if rest == 0 {
            break;
        }
    }
    let text = buffer.get(buffer.len() - digits..).and_then(|digits| std::str::from_utf8(digits).ok());
    visit(text.unwrap_or_default())
}

/// Members of `additional_properties` that are never returned, wherever they occur.
///
/// `direct_source` and the catchup `source`/`extra_attributes` hold provider URLs (credentials live in their path);
/// `video`/`audio` are stored as compressed blobs that mean nothing to a client.
const DROPPED_PROPERTY_KEYS: &[&str] = &["direct_source", "source", "extra_attributes", "video", "audio"];

/// Text that carries credentials in a form that can be recognized by looking at the value alone.
pub(in crate::api::endpoints) fn looks_credential_bearing(text: &str) -> bool {
    if let Some(scheme_end) = text.find("://") {
        let authority = text[scheme_end + 3..].split(['/', '?', '#']).next().unwrap_or_default();
        if authority.contains('@') {
            return true;
        }
    }
    if !text.contains('=') {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    ["username=", "password=", "token=", "apikey=", "api_key="].iter().any(|marker| lower.contains(marker))
}

fn is_dropped_property_key(key: &str) -> bool {
    DROPPED_PROPERTY_KEYS.contains(&key) || key == "url" || key.ends_with("_url")
}

fn sanitize_json(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|key, member| {
                if is_dropped_property_key(key) {
                    return false;
                }
                sanitize_json(member);
                !matches!(member, Value::String(text) if looks_credential_bearing(text))
            });
        }
        Value::Array(members) => {
            for member in members.iter_mut() {
                sanitize_json(member);
            }
            members.retain(|member| !matches!(member, Value::String(text) if looks_credential_bearing(text)));
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

/// `additional_properties` as JSON with every URL-like or credential-bearing member removed.
pub(in crate::api::endpoints) fn sanitized_additional_properties(properties: &StreamProperties) -> Value {
    let mut value = serde_json::to_value(properties).unwrap_or(Value::Null);
    sanitize_json(&mut value);
    value
}

/// A text value as returned to the client; `null` when it looks credential-bearing.
fn visible_text(text: &str) -> Value {
    if looks_credential_bearing(text) {
        Value::Null
    } else {
        Value::from(text)
    }
}

/// The EPG channel ids of a target's EPG database, for classifying playlist items.
pub(super) struct EpgLookup {
    keys: EpgKeySet,
    case: EpgIdOutputCase,
}

impl EpgLookup {
    pub(super) fn new(keys: EpgKeySet, case: EpgIdOutputCase) -> Self { Self { keys, case } }

    /// The id is canonicalized like the keys of the EPG database are written (the target's output casing).
    pub(super) fn classify(&self, epg_channel_id: Option<&str>) -> EpgStatus {
        let Some(id) = epg_channel_id.map(str::trim).filter(|id| !id.is_empty()) else {
            return EpgStatus::MissingId;
        };
        let known = match self.case {
            EpgIdOutputCase::Preserve => self.keys.contains(id),
            EpgIdOutputCase::LowercaseAscii => with_folded_epg_id(id, |folded| self.keys.contains(folded)),
        };
        if known {
            EpgStatus::Matched
        } else {
            EpgStatus::Unmatched
        }
    }
}

fn field_value<R: StoredPlaylistRecord>(
    record: &R,
    field: ItemField,
    epg: Option<&EpgLookup>,
    aliases: Option<&InputAliasMap>,
) -> Value {
    match field {
        ItemField::VirtualId => Value::from(record.virtual_id()),
        ItemField::ProviderId => Value::from(record.provider_id().into_owned()),
        ItemField::OverrideId => {
            aliases.and_then(|aliases| record.override_id(aliases)).map_or(Value::Null, |id| Value::from(&*id))
        }
        ItemField::Name => Value::from(record.name()),
        ItemField::Title => Value::from(record.title()),
        ItemField::Group => Value::from(record.group()),
        ItemField::ItemType => Value::from(record.item_type().as_str()),
        ItemField::Cluster => Value::from(cluster_name(record.cluster())),
        ItemField::EpgChannelId => record.epg_channel_id().map_or(Value::Null, Value::from),
        ItemField::CategoryId => record.category_id().map_or(Value::Null, Value::from),
        ItemField::ChannelNo => Value::from(record.channel_no()),
        ItemField::Logo => visible_text(record.logo()),
        ItemField::LogoSmall => visible_text(record.logo_small()),
        ItemField::ParentCode => Value::from(record.parent_code()),
        ItemField::Rec => Value::from(record.rec()),
        ItemField::InputName => Value::from(record.input_name()),
        ItemField::InputStreamId => Value::from(record.input_stream_id()),
        ItemField::SourceOrdinal => Value::from(record.source_ordinal()),
        ItemField::AdditionalProperties => {
            record.additional_properties().map_or(Value::Null, sanitized_additional_properties)
        }
        ItemField::EpgStatus => {
            epg.map_or(Value::Null, |lookup| Value::from(lookup.classify(record.epg_channel_id()).name()))
        }
    }
}

/// One projected record: the requested fields in request order, keyed by their static wire names.
///
/// Serialized as a JSON object; keeping the keys as `&'static str` spares a `String` per field and record.
#[derive(Debug, PartialEq)]
struct ItemRow(Vec<(&'static str, Value)>);

impl Serialize for ItemRow {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|(key, value)| (*key, value)))
    }
}

/// The record as a JSON object holding exactly `fields`, in that order.
fn project<R: StoredPlaylistRecord>(
    record: &R,
    fields: &[ItemField],
    epg: Option<&EpgLookup>,
    aliases: Option<&InputAliasMap>,
) -> ItemRow {
    ItemRow(fields.iter().map(|field| (field.name(), field_value(record, *field, epg, aliases))).collect())
}

/// Whether `needle` occurs in the `field` text of the record, without allocating.
///
/// `override_id` is matched exactly: it is an id, not text, and a substring of a hash is a false positive.
fn search_matches<R: StoredPlaylistRecord>(
    record: &R,
    field: ItemSearchField,
    needle: &CaseInsensitiveNeedle,
    aliases: Option<&InputAliasMap>,
) -> bool {
    match field {
        ItemSearchField::Name => needle.is_in(record.name()),
        ItemSearchField::Title => needle.is_in(record.title()),
        ItemSearchField::Group => needle.is_in(record.group()),
        ItemSearchField::EpgChannelId => needle.is_in(record.epg_channel_id().unwrap_or_default()),
        ItemSearchField::ProviderId => record.with_provider_id(|provider_id| needle.is_in(provider_id)),
        ItemSearchField::OverrideId => {
            aliases.and_then(|aliases| record.override_id(aliases)).is_some_and(|id| needle.is_exact(&id))
        }
        ItemSearchField::InputName => needle.is_in(record.input_name()),
    }
}

/// What a record has to satisfy to be counted; every criterion that is set must hold.
struct ItemFilter<'a> {
    needle: Option<&'a CaseInsensitiveNeedle>,
    search_fields: &'a [ItemSearchField],
    group: Option<&'a str>,
    epg: Option<&'a EpgLookup>,
    epg_status: &'a [EpgStatus],
    /// Only set when `override_id` is projected or searched; `None` keeps the record scan free of it.
    aliases: Option<&'a InputAliasMap>,
}

impl ItemFilter<'_> {
    fn matches<R: StoredPlaylistRecord>(&self, record: &R) -> bool {
        if self.group.is_some_and(|group| record.group() != group) {
            return false;
        }
        if let Some(needle) = self.needle {
            if !self.search_fields.iter().any(|field| search_matches(record, *field, needle, self.aliases)) {
                return false;
            }
        }
        if !self.epg_status.is_empty() {
            let Some(lookup) = self.epg else { return false };
            if !self.epg_status.contains(&lookup.classify(record.epg_channel_id())) {
                return false;
            }
        }
        true
    }
}

/// A target lists a series cluster without the episode rows, like the Web UI playlist does
/// (`get_playlist_for_target`), so counts match what the UI shows.
pub(in crate::api::endpoints) fn visible_in_target_listing<R: StoredPlaylistRecord>(
    cluster: XtreamCluster,
    record: &R,
) -> bool {
    !cluster.is_series() || !record.item_type().is_series()
}

struct ItemPage {
    total_matched: usize,
    /// Stored records the database reader could not decode; they are in neither `total_matched` nor `items`.
    skipped_records: usize,
    items: Vec<ItemRow>,
    /// `(parent input, kind name, override id)` of matched stored
    /// records that are also hidden overlay rows; collected only
    /// for target listings, bounded by the hidden key set, so a
    /// full scan keeps no per-record keys.
    matched_keys: std::collections::HashSet<(String, &'static str, String)>,
}

/// The override kind of one listing cluster.
fn kind_for_cluster(cluster: XtreamCluster) -> OverrideItemKind {
    match cluster {
        XtreamCluster::Live => OverrideItemKind::Live,
        XtreamCluster::Video => OverrideItemKind::Vod,
        XtreamCluster::Series => OverrideItemKind::Series,
    }
}

/// Wire name of an override kind, as used in hidden key tuples.
pub(in crate::api::endpoints) fn override_kind_name(kind: OverrideItemKind) -> &'static str {
    match kind {
        OverrideItemKind::Live => "live",
        OverrideItemKind::Vod => "vod",
        OverrideItemKind::Series => "series",
    }
}

/// The hidden-overlay identity of one record: parent input, kind
/// name and override id. `None` without an override id.
pub(in crate::api::endpoints) fn stored_item_key<R: StoredPlaylistRecord>(
    record: &R,
    aliases: &InputAliasMap,
) -> Option<(String, &'static str, String)> {
    let id = record.override_id(aliases)?;
    let parent = aliases.parent_of(record.input_name()).unwrap_or(record.input_name()).to_string();
    Some((parent, override_kind_name(OverrideItemKind::from(record.item_type())), id.to_string()))
}

/// Drains a record stream, calls `visit` for every record and returns how many stored records the reader could not
/// decode and skipped.
///
/// The skip count is complete only once the stream is exhausted, so it is read after the loop. A stream error aborts
/// the drain: a partial result must not be mistaken for a complete one.
pub(in crate::api::endpoints) async fn drain_records<R>(
    mut records: LockedReceiverStream<Result<R, TuliproxError>>,
    mut visit: impl FnMut(R) -> ControlFlow<()>,
) -> Result<usize, TuliproxError> {
    while let Some(entry) = records.next().await {
        if visit(entry?).is_break() {
            break;
        }
    }
    Ok(records.skipped_records())
}

/// Runs `read` on the optional record stream of a source; `None` when no database is stored.
pub(super) async fn read_stored<R, T, F>(
    records: Option<LockedReceiverStream<Result<R, TuliproxError>>>,
    read: impl FnOnce(LockedReceiverStream<Result<R, TuliproxError>>) -> F,
) -> Result<Option<T>, TuliproxError>
where
    F: Future<Output = Result<T, TuliproxError>>,
{
    match records {
        Some(records) => read(records).await.map(Some),
        None => Ok(None),
    }
}

/// One pass over the stored records: counts every match and keeps only the requested window.
/// No per-record keys are retained; callers that need the hidden
/// intersection use [`collect_page_tracked`] with the hidden set.
async fn collect_page<R>(
    records: LockedReceiverStream<Result<R, TuliproxError>>,
    visible: impl Fn(&R) -> bool,
    filter: &ItemFilter<'_>,
    fields: &[ItemField],
    window: PageWindow,
) -> Result<ItemPage, TuliproxError>
where
    R: StoredPlaylistRecord,
{
    collect_page_inner(records, visible, filter, fields, window, None).await
}

/// [`collect_page`] variant that retains only the matched keys
/// present in `track_intersection`, so retained keys stay bounded
/// by the hidden overlay size instead of the playlist size.
#[allow(clippy::too_many_arguments)]
async fn collect_page_tracked<R>(
    records: LockedReceiverStream<Result<R, TuliproxError>>,
    visible: impl Fn(&R) -> bool,
    filter: &ItemFilter<'_>,
    fields: &[ItemField],
    window: PageWindow,
    track_intersection: Option<&std::collections::HashSet<(String, &'static str, String)>>,
) -> Result<ItemPage, TuliproxError>
where
    R: StoredPlaylistRecord,
{
    collect_page_inner(records, visible, filter, fields, window, track_intersection).await
}

async fn collect_page_inner<R>(
    records: LockedReceiverStream<Result<R, TuliproxError>>,
    visible: impl Fn(&R) -> bool,
    filter: &ItemFilter<'_>,
    fields: &[ItemField],
    window: PageWindow,
    track_intersection: Option<&std::collections::HashSet<(String, &'static str, String)>>,
) -> Result<ItemPage, TuliproxError>
where
    R: StoredPlaylistRecord,
{
    let mut total_matched = 0_usize;
    let mut items = Vec::with_capacity(window.limit.min(DEFAULT_PAGE_LIMIT as usize));
    let mut matched_keys: std::collections::HashSet<(String, &'static str, String)> = std::collections::HashSet::new();
    let skipped_records = drain_records(records, |record| {
        if !visible(&record) || !filter.matches(&record) {
            return ControlFlow::Continue(());
        }
        if let Some(track) = track_intersection {
            if let Some(aliases) = filter.aliases {
                if let Some(key) = stored_item_key(&record, aliases) {
                    if track.contains(&key) {
                        matched_keys.insert(key);
                    }
                }
            }
        }
        if window.contains(total_matched) {
            items.push(project(&record, fields, filter.epg, filter.aliases));
        }
        total_matched += 1;
        ControlFlow::Continue(())
    })
    .await?;
    Ok(ItemPage { total_matched, skipped_records, items, matched_keys })
}

/// [`collect_page`] over the optional record stream of a source; `None` when no database is stored.
async fn collect_stored_page<R>(
    records: Option<LockedReceiverStream<Result<R, TuliproxError>>>,
    visible: impl Fn(&R) -> bool,
    filter: &ItemFilter<'_>,
    fields: &[ItemField],
    window: PageWindow,
) -> Result<Option<ItemPage>, TuliproxError>
where
    R: StoredPlaylistRecord,
{
    read_stored(records, |records| collect_page(records, visible, filter, fields, window)).await
}

/// [`collect_page_tracked`] over the optional record stream of a source.
#[allow(clippy::too_many_arguments)]
async fn collect_stored_page_tracked<R>(
    records: Option<LockedReceiverStream<Result<R, TuliproxError>>>,
    visible: impl Fn(&R) -> bool,
    filter: &ItemFilter<'_>,
    fields: &[ItemField],
    window: PageWindow,
    track_intersection: Option<&std::collections::HashSet<(String, &'static str, String)>>,
) -> Result<Option<ItemPage>, TuliproxError>
where
    R: StoredPlaylistRecord,
{
    read_stored(records, |records| collect_page_tracked(records, visible, filter, fields, window, track_intersection))
        .await
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct ItemsQuery {
    target: Option<String>,
    input: Option<String>,
    cluster: Option<String>,
    offset: Option<u32>,
    limit: Option<u32>,
    search: Option<String>,
    search_field: Option<Vec<String>>,
    group: Option<String>,
    fields: Option<Vec<String>>,
    epg_status: Option<Vec<String>>,
}

#[derive(Debug)]
enum SourceName {
    Target(String),
    Input(String),
}

/// The request after every parameter has been checked.
#[derive(Debug)]
struct ValidatedItemsQuery {
    source: SourceName,
    cluster: XtreamCluster,
    window: PageWindow,
    needle: Option<CaseInsensitiveNeedle>,
    search_fields: Vec<ItemSearchField>,
    group: Option<String>,
    fields: Vec<ItemField>,
    epg_status: Vec<EpgStatus>,
}

impl ValidatedItemsQuery {
    fn parse(query: ItemsQuery) -> Result<Self, InspectError> {
        let source = match (non_empty(query.target), non_empty(query.input)) {
            (Some(target), None) => SourceName::Target(target),
            (None, Some(input)) => SourceName::Input(input),
            (None, None) => return Err(InspectError::bad_request("Exactly one of 'target' or 'input' is required")),
            (Some(_), Some(_)) => {
                return Err(InspectError::bad_request("Give either 'target' or 'input', not both"));
            }
        };
        let cluster = parse_cluster(query.cluster.as_deref())?;
        let mut search_fields = parse_enum_list::<ItemSearchField>("search_field", query.search_field.as_deref())?;
        if search_fields.is_empty() {
            search_fields.extend_from_slice(DEFAULT_SEARCH_FIELDS);
        }
        let mut fields = parse_enum_list::<ItemField>("fields", query.fields.as_deref())?;
        if fields.is_empty() {
            fields.extend_from_slice(DEFAULT_ITEM_FIELDS);
        }
        let epg_status = parse_enum_list::<EpgStatus>("epg_status", query.epg_status.as_deref())?;
        if matches!(source, SourceName::Input(_)) && (!epg_status.is_empty() || fields.contains(&ItemField::EpgStatus))
        {
            return Err(InspectError::bad_request(
                "epg_status is only available for a target; an input has no EPG database",
            ));
        }
        Ok(Self {
            source,
            cluster,
            window: PageWindow::resolve(query.offset, query.limit, DEFAULT_PAGE_LIMIT, MAX_PAGE_LIMIT),
            needle: CaseInsensitiveNeedle::new(query.search.as_deref()),
            search_fields,
            group: query.group.filter(|group| !group.is_empty()),
            fields,
            epg_status,
        })
    }

    fn wants_epg(&self) -> bool { !self.epg_status.is_empty() || self.fields.contains(&ItemField::EpgStatus) }

    /// Whether the request needs the override-key alias map: `override_id` is projected, or searched by text.
    fn wants_override_id(&self) -> bool {
        self.fields.contains(&ItemField::OverrideId)
            || (self.needle.is_some() && self.search_fields.contains(&ItemSearchField::OverrideId))
    }
}

#[derive(Serialize)]
struct SourceRef<'a> {
    kind: &'static str,
    name: &'a str,
}

#[derive(Serialize)]
struct ItemsResponse<'a> {
    source: SourceRef<'a>,
    cluster: &'static str,
    total_matched: usize,
    skipped_records: usize,
    offset: usize,
    limit: usize,
    limit_clamped: bool,
    returned: usize,
    has_more: bool,
    items: Vec<ItemRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

const NO_STORED_PLAYLIST_NOTE: &str =
    "No stored playlist database exists yet for this source (it was never updated); total_matched 0 does not mean the \
     source is empty.";

fn skipped_records_note(skipped_records: usize) -> String {
    format!(
        "{skipped_records} stored record(s) could not be read and are missing from this listing; total_matched does \
         not include them (see the server log)."
    )
}

/// Outcome of reading one source: the records' page, or `None` when no database is stored.
type SourcePage = Option<ItemPage>;

impl<'a> ItemsResponse<'a> {
    fn new(kind: &'static str, name: &'a str, query: &ValidatedItemsQuery, page: SourcePage) -> Self {
        // Without a database nothing can have been skipped, so at most one of the two notes applies.
        let note = match &page {
            None => Some(NO_STORED_PLAYLIST_NOTE.to_string()),
            Some(page) if page.skipped_records > 0 => Some(skipped_records_note(page.skipped_records)),
            Some(_) => None,
        };
        let page = page.unwrap_or(ItemPage {
            total_matched: 0,
            skipped_records: 0,
            items: Vec::new(),
            matched_keys: std::collections::HashSet::new(),
        });
        let returned = page.items.len();
        Self {
            source: SourceRef { kind, name },
            cluster: cluster_name(query.cluster),
            total_matched: page.total_matched,
            skipped_records: page.skipped_records,
            offset: query.window.offset,
            limit: query.window.limit,
            limit_clamped: query.window.limit_clamped,
            returned,
            has_more: query.window.has_more(page.total_matched, returned),
            items: page.items,
            note,
        }
    }
}

fn read_failure(source: &str, err: &TuliproxError) -> InspectError {
    error!("Failed to read the stored playlist of {source}: {err}");
    InspectError::internal("Failed to read the stored playlist database; see the server log")
}

/// Whether the effective override delta hides the item: the target delta wins over the input
/// delta, and a clear or an explicit `false` shows the item again.
fn effective_hidden(input_override: Option<&ItemOverride>, target_override: Option<&ItemOverride>) -> bool {
    match target_override {
        Some(item) if !item.hidden.is_keep() => matches!(item.hidden, FieldDelta::Set(true)),
        _ => input_override.is_some_and(|item| matches!(item.hidden, FieldDelta::Set(true))),
    }
}

fn override_section(sections: &InputOverrideSections, kind: OverrideItemKind) -> &BTreeMap<String, ItemOverride> {
    match kind {
        OverrideItemKind::Live => &sections.live,
        OverrideItemKind::Vod => &sections.vod,
        OverrideItemKind::Series => &sections.series,
    }
}

/// Appends hidden overlay rows after the preset rows: their global positions start at the preset
/// match count, so only the slice inside the requested window is kept.
/// Only tests call this with pre-projected rows; the production
/// path projects inside the window directly in `finish_target_page`.
#[cfg(test)]
fn merge_hidden_items(page: &mut ItemPage, hidden: Vec<ItemRow>, window: PageWindow) {
    let preset_total = page.total_matched;
    page.total_matched += hidden.len();
    let start = window.offset.max(preset_total);
    // Saturating: offsets near usize::MAX pass validation on
    // 32-bit targets and must not overflow the exclusive end.
    let end = window.offset.saturating_add(window.limit).min(preset_total + hidden.len());
    if start < end {
        page.items.extend(hidden.into_iter().skip(start - preset_total).take(end - start));
    }
}

/// Stream of raw input records reduced to their headers, as the hidden overlay consumes them.
/// Carries the producer's skip counter through the header adapter:
/// a record that failed to decode is skipped without yielding an
/// error, so the counter is the only signal that the pass missed
/// rows a later cache entry must not claim to cover.
pub struct HiddenHeaderStream {
    inner: futures::stream::BoxStream<'static, Result<PlaylistItemHeader, TuliproxError>>,
    skipped: Vec<Arc<std::sync::atomic::AtomicUsize>>,
}

impl HiddenHeaderStream {
    fn new(
        inner: futures::stream::BoxStream<'static, Result<PlaylistItemHeader, TuliproxError>>,
        skipped: impl IntoIterator<Item = Arc<std::sync::atomic::AtomicUsize>>,
    ) -> Self {
        Self { inner, skipped: skipped.into_iter().collect() }
    }

    fn skipped_records(&self) -> usize {
        self.skipped.iter().map(|counter| counter.load(std::sync::atomic::Ordering::Acquire)).sum()
    }
}

impl futures::Stream for HiddenHeaderStream {
    type Item = Result<PlaylistItemHeader, TuliproxError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

/// One effectively hidden override id of one parent input, with both override layers.
struct HiddenWanted {
    kind: OverrideItemKind,
    kind_name: &'static str,
    id: String,
    input_override: Option<ItemOverride>,
    target_override: Option<ItemOverride>,
}

/// The wanted ids of one parent input: one streamed pass resolves all of them.
struct HiddenGroup {
    parent: String,
    input: Arc<ConfigInput>,
    wanted: Vec<HiddenWanted>,
}

/// Groups the hidden keys by parent input, keeping the (parent, kind, id) order of the map.
fn group_hidden_keys(keys: &HiddenKeyMap, inputs_by_parent: &HashMap<String, Arc<ConfigInput>>) -> Vec<HiddenGroup> {
    let mut groups: Vec<HiddenGroup> = Vec::new();
    for ((parent, kind_name, id), (kind, input_override, target_override)) in keys {
        let Some(input) = inputs_by_parent.get(parent) else {
            continue;
        };
        let wanted = HiddenWanted {
            kind: *kind,
            kind_name,
            id: id.clone(),
            input_override: input_override.clone(),
            target_override: target_override.clone(),
        };
        match groups.iter_mut().find(|group| &group.parent == parent) {
            Some(group) => group.wanted.push(wanted),
            None => groups.push(HiddenGroup { parent: parent.clone(), input: Arc::clone(input), wanted: vec![wanted] }),
        }
    }
    groups
}

/// Parent inputs feeding `target`, in source order, plus the alias map of the loaded sources.
fn hidden_parents(
    app_state: &AppState,
    target: &ConfigTarget,
) -> (Vec<String>, InputAliasMap, HashMap<String, Arc<ConfigInput>>) {
    let sources = app_state.app_config.sources.load();
    let aliases = InputAliasMap::from_inputs(&sources.inputs);
    let mut parents: Vec<String> = Vec::new();
    let mut inputs_by_parent: HashMap<String, Arc<ConfigInput>> = HashMap::new();
    for block in &sources.sources {
        if block.targets.iter().any(|candidate| candidate.name == target.name) {
            for input_name in &block.inputs {
                let parent = aliases.parent_of(input_name).unwrap_or(input_name.as_ref()).to_string();
                if !parents.contains(&parent) {
                    parents.push(parent);
                }
            }
        }
    }
    for parent in &parents {
        if let Some(input) = sources
            .inputs
            .iter()
            .find(|input| aliases.parent_of(&input.name).unwrap_or(input.name.as_ref()) == parent.as_str())
        {
            inputs_by_parent.insert(parent.clone(), Arc::clone(input));
        }
    }
    // A disabled input no longer feeds the target: its stored
    // database must not contribute hidden rows, and dropping the
    // parent here also drops it from the fingerprint, so the
    // eligibility change invalidates cached overlays on its own.
    parents.retain(|parent| inputs_by_parent.get(parent).is_some_and(|input| input.enabled));
    inputs_by_parent.retain(|parent, _| parents.contains(parent));
    (parents, aliases, inputs_by_parent)
}

/// Length and modification time of the stored input database `input` serves for `cluster`,
/// plus the resolved catalog identity for Stalker inputs (0 otherwise).
async fn hidden_input_db_stamp(app_state: &AppState, input: &ConfigInput, cluster: XtreamCluster) -> (u64, u128, u64) {
    let app_config = &app_state.app_config;
    let storage_dir = app_config.config.load().storage_dir.clone();
    let storage_path = get_input_storage_path(&input.name, &storage_dir).await.ok();
    let path = match storage_path {
        Some(storage_path) if input.input_type.is_xtream() => Some(xtream_get_file_path(&storage_path, cluster)),
        Some(storage_path) if input.input_type.is_m3u() => {
            Some(get_input_m3u_playlist_file_path(&storage_path, &input.name))
        }
        Some(storage_path) if input.is_media_server_with_plugins(&app_state.plugins) => {
            Some(get_input_media_server_playlist_file_path(&storage_path, &input.name))
        }
        Some(storage_path) if input.input_type.is_stalker() => {
            // The active manifest is rewritten on every publish, so
            // its stamp covers the generation files the opener reads.
            Some(
                tuliprox_repository::get_stalker_storage_path(&storage_path)
                    .join(tuliprox_repository::stalker_generation_repository::ACTIVE_MANIFEST),
            )
        }
        _ => None,
    };
    // The same resolved identity the opener uses, so a portal or
    // device change misses the cache even when the manifest stamp
    // does not move.
    let catalog_identity = if input.input_type.is_stalker() {
        let portal_url = input.resolve_url(&input.url).map_or_else(|_| input.url.clone(), std::borrow::Cow::into_owned);
        input.stalker.as_ref().map_or(0, |stalker| stalker.identity_fingerprint(&portal_url))
    } else {
        0
    };
    let mut stamp = match path {
        Some(path) => match tokio::fs::metadata(&path).await {
            Ok(meta) => {
                let nanos = meta
                    .modified()
                    .ok()
                    .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |duration| duration.as_nanos());
                (meta.len(), nanos, catalog_identity)
            }
            Err(_) => (0, 0, catalog_identity),
        },
        None => (0, 0, catalog_identity),
    };
    // Enabled M3U aliases feed the same hidden resolution through
    // their own databases, so their stamps fold into the parent
    // stamp: an alias-only catalog change must miss the cache.
    if input.input_type.is_m3u() {
        if let Some(aliases) = input.get_enabled_aliases() {
            for alias in aliases {
                let alias_stamp = Box::pin(hidden_input_db_stamp(app_state, &input.as_input(alias), cluster)).await;
                stamp.0 = stamp.0.saturating_add(alias_stamp.0);
                stamp.1 = stamp.1.saturating_add(alias_stamp.1);
                stamp.2 = stamp.2.wrapping_add(alias_stamp.2);
            }
        }
    }
    stamp
}

/// The fingerprint hidden rows depend on: override content revisions (read without parsing)
/// and the database stamps of the feeding inputs.
async fn hidden_fingerprint(
    app_state: &AppState,
    target: &ConfigTarget,
    cluster: XtreamCluster,
    parents: &[String],
    inputs_by_parent: &HashMap<String, Arc<ConfigInput>>,
    aliases: &InputAliasMap,
) -> HiddenOverlayFingerprint {
    let repository = app_state.override_repository();
    let target_revision = match repository.revision(&OverrideScope::Target(target.name.clone())).await {
        Ok(revision) => revision.to_string(),
        Err(err) => {
            error!("Failed to read the target override revision for hidden items of '{}': {err}", target.name);
            String::new()
        }
    };
    let mut inputs = Vec::with_capacity(parents.len());
    for parent in parents {
        let override_revision = match repository.revision(&OverrideScope::Input(parent.clone())).await {
            Ok(revision) => revision.to_string(),
            Err(_) => String::new(),
        };
        let (db_len, db_mtime_nanos, catalog_identity) = match inputs_by_parent.get(parent) {
            Some(input) => hidden_input_db_stamp(app_state, input, cluster).await,
            None => (0, 0, 0),
        };
        inputs.push(HiddenInputFingerprint {
            parent: parent.clone(),
            override_revision,
            db_len,
            db_mtime_nanos,
            catalog_identity,
        });
    }
    HiddenOverlayFingerprint { target_revision, inputs, aliases: aliases.parent_pairs() }
}

/// Loads the target and input override files and collects the effectively hidden items
/// of the one kind the requested cluster lists. Other kinds never
/// resolve from this cluster's records, so collecting them would
/// send every listing into a full input scan that cannot finish.
/// Outcome of one hide collection: the wanted keys, whether every
/// file read completed, and the revision of each file that
/// supplied rows. A malformed or unsupported file counts as absent
/// (processing skips that layer the same way); a failed read is
/// incomplete and its revision is missing, so the caller serves
/// the rows once without caching them.
struct CollectedHidden {
    keys: HiddenKeyMap,
    complete: bool,
    target_revision: Option<String>,
    input_revisions: HashMap<String, String>,
}

/// Merges the target file sections under their parent input,
/// mirroring processing: a section named for a configured alias
/// lands under the parent, and a later section wins a duplicate
/// key.
fn normalized_target_sections(
    file: &shared::model::TargetOverrideFile,
    aliases: &InputAliasMap,
) -> HashMap<String, InputOverrideSections> {
    let mut merged: HashMap<String, InputOverrideSections> = HashMap::new();
    for (input_key, sections) in &file.inputs {
        let parent = aliases.parent_of(input_key).unwrap_or(input_key.as_str()).to_string();
        let entry = merged.entry(parent).or_default();
        entry.live.extend(sections.live.iter().map(|(id, item)| (id.clone(), item.clone())));
        entry.vod.extend(sections.vod.iter().map(|(id, item)| (id.clone(), item.clone())));
        entry.series.extend(sections.series.iter().map(|(id, item)| (id.clone(), item.clone())));
    }
    merged
}

async fn collect_hidden_keys(
    app_state: &Arc<AppState>,
    target: &ConfigTarget,
    parents: &[String],
    cluster: XtreamCluster,
    aliases: &InputAliasMap,
) -> CollectedHidden {
    let mut complete = true;
    let mut target_revision: Option<String> = None;
    let target_sections_by_parent: HashMap<String, InputOverrideSections> =
        match app_state.override_repository().load(&OverrideScope::Target(target.name.clone())).await {
            Ok(loaded) => {
                target_revision = Some(loaded.revision.to_string());
                match loaded.parsed {
                    OverrideParseResult::Valid {
                        file: crate::repository::ParsedOverrideFile::Target(file), ..
                    } => normalized_target_sections(&file, aliases),
                    // A malformed or unsupported target file is an
                    // absent layer, as in processing: valid input
                    // hides still collect underneath it.
                    _ => HashMap::new(),
                }
            }
            Err(err) => {
                error!("Failed to read the target overrides for hidden items of '{}': {err}", target.name);
                complete = false;
                HashMap::new()
            }
        };

    let mut hidden_keys: HiddenKeyMap = BTreeMap::new();
    let mut input_revisions: HashMap<String, String> = HashMap::new();
    for parent in parents {
        let input_sections =
            if let Ok(loaded) = app_state.override_repository().load(&OverrideScope::Input(parent.clone())).await {
                input_revisions.insert(parent.clone(), loaded.revision.to_string());
                match loaded.parsed {
                    OverrideParseResult::Valid { file: crate::repository::ParsedOverrideFile::Input(file), .. } => {
                        Some(file.sections)
                    }
                    _ => None,
                }
            } else {
                complete = false;
                None
            };
        let target_sections = target_sections_by_parent.get(parent);
        for kind in [kind_for_cluster(cluster)] {
            let mut ids: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
            if let Some(sections) = &input_sections {
                ids.extend(override_section(sections, kind).keys().map(String::as_str));
            }
            if let Some(sections) = target_sections {
                ids.extend(override_section(sections, kind).keys().map(String::as_str));
            }
            for id in ids {
                let input_override =
                    input_sections.as_ref().and_then(|sections| override_section(sections, kind).get(id));
                let target_override = target_sections.and_then(|sections| override_section(sections, kind).get(id));
                if effective_hidden(input_override, target_override) {
                    let kind_name = override_kind_name(kind);
                    hidden_keys.insert(
                        (parent.clone(), kind_name, id.to_string()),
                        (kind, input_override.cloned(), target_override.cloned()),
                    );
                }
            }
        }
    }
    CollectedHidden { keys: hidden_keys, complete, target_revision, input_revisions }
}

/// (parent, kind name, id) -> (kind, input override, target override) for effectively hidden items.
type HiddenKeyMap =
    BTreeMap<(String, &'static str, String), (OverrideItemKind, Option<ItemOverride>, Option<ItemOverride>)>;

/// Resolves every hidden group with one streamed pass per parent input: the pass stops as
/// soon as every wanted id of the group is found, so no group rescans the input per item.
/// The override id is not the database key in general (Xtream keys are numeric, M3U url-hash
/// ids differ from provider ids), so a keyed lookup cannot replace the pass. Rows keep the
/// (parent, kind, id) order of the hidden key map.
async fn resolve_hidden_rows<O, Fut>(
    groups: Vec<HiddenGroup>,
    cluster: XtreamCluster,
    aliases: &InputAliasMap,
    opener: &mut O,
) -> (Vec<PlaylistItemHeader>, bool, Vec<(String, HiddenWanted)>)
where
    O: FnMut(Arc<ConfigInput>, XtreamCluster) -> Fut,
    Fut: Future<Output = Option<HiddenHeaderStream>> + Send,
{
    let mut resolved: Vec<(String, &'static str, String, PlaylistItemHeader)> = Vec::new();
    let mut unresolved: Vec<(String, HiddenWanted)> = Vec::new();
    // A stream error or a missing input stream leaves the rows partial: the
    // caller serves them once but must not cache them under a fingerprint
    // that a later successful read would still match.
    let mut complete = true;
    for group in groups {
        let mut pending: HashMap<String, Vec<HiddenWanted>> = HashMap::new();
        for wanted in group.wanted {
            pending.entry(wanted.id.clone()).or_default().push(wanted);
        }
        let Some(mut records) = opener(Arc::clone(&group.input), cluster).await else {
            if !pending.is_empty() {
                complete = false;
            }
            unresolved.extend(pending.into_values().flatten().map(|wanted| (group.parent.clone(), wanted)));
            continue;
        };
        while let Some(entry) = records.next().await {
            let mut header = match entry {
                Ok(header) => header,
                Err(err) => {
                    error!("Failed to read hidden items of input '{}': {err}", group.input.name);
                    if !pending.is_empty() {
                        complete = false;
                    }
                    break;
                }
            };
            if !visible_in_target_listing(cluster, &header) {
                continue;
            }
            let Some(id) = header.override_id(aliases) else {
                continue;
            };
            let kind = OverrideItemKind::from(header.item_type);
            let Some(candidates) = pending.get_mut(id.as_ref()) else {
                continue;
            };
            let Some(position) = candidates.iter().position(|wanted| wanted.kind == kind) else {
                continue;
            };
            let wanted = candidates.remove(position);
            if candidates.is_empty() {
                pending.remove(id.as_ref());
            }
            if let Some(override_item) = &wanted.input_override {
                apply_override(&mut header, override_item);
            }
            if let Some(override_item) = &wanted.target_override {
                apply_override(&mut header, override_item);
            }
            resolved.push((group.parent.clone(), wanted.kind_name, wanted.id, header));
            if pending.is_empty() {
                break;
            }
        }
        // Records the producer skipped on decode failure never
        // surface as errors: a pass that skipped any cannot claim
        // a complete overlay for the cache.
        if records.skipped_records() > 0 {
            complete = false;
        }
        unresolved.extend(pending.into_values().flatten().map(|wanted| (group.parent.clone(), wanted)));
    }
    resolved.sort_by(|left, right| (&left.0, left.1, &left.2).cmp(&(&right.0, right.1, &right.2)));
    (resolved.into_iter().map(|(_, _, _, header)| header).collect(), complete, unresolved)
}

/// Resolves hidden ids that no raw input row matched against the
/// published target playlist. Target-managed channels (plugin
/// insertions) can exist only there: without this fallback a hide on
/// such a channel would leave no row to show again. Rows resolved
/// here are served once and never cached, because the fingerprint
/// does not cover the target database.
async fn resolve_hidden_from_target(
    app_state: &Arc<AppState>,
    target: &ConfigTarget,
    cluster: XtreamCluster,
    aliases: &InputAliasMap,
    unresolved: Vec<(String, HiddenWanted)>,
) -> Vec<PlaylistItemHeader> {
    let mut pending: HashMap<(String, &'static str, String), Vec<HiddenWanted>> = HashMap::new();
    for (parent, wanted) in unresolved {
        pending.entry((parent, wanted.kind_name, wanted.id.clone())).or_default().push(wanted);
    }
    if pending.is_empty() {
        return Vec::new();
    }
    let wanted_total: usize = pending.values().map(Vec::len).sum();
    let mut found: Vec<PlaylistItemHeader> = Vec::new();
    let mut visit = |header: PlaylistItemHeader, found: &mut Vec<PlaylistItemHeader>| {
        if found.len() >= wanted_total || !visible_in_target_listing(cluster, &header) {
            return;
        }
        let Some(key) = stored_item_key(&header, aliases) else { return };
        let Some(candidates) = pending.get_mut(&key) else { return };
        let kind = OverrideItemKind::from(header.item_type);
        let Some(position) = candidates.iter().position(|wanted| wanted.kind == kind) else { return };
        let wanted = candidates.remove(position);
        let mut header = header;
        if let Some(override_item) = &wanted.input_override {
            apply_override(&mut header, override_item);
        }
        if let Some(override_item) = &wanted.target_override {
            apply_override(&mut header, override_item);
        }
        found.push(header);
    };
    if target.has_output(TargetType::Xtream) {
        if let Some(mut records) =
            tuliprox_repository::iter_raw_xtream_target_playlist(&app_state.app_config, target, cluster).await
        {
            while let Some(entry) = records.next().await {
                if let Ok(item) = entry {
                    visit(PlaylistItem::from(&item).header, &mut found);
                }
                if found.len() >= wanted_total {
                    break;
                }
            }
        }
    } else if target.has_output(TargetType::M3u) || target.has_output(TargetType::Subsonic) {
        if let Some(mut records) =
            tuliprox_repository::iter_raw_m3u_target_playlist(&app_state.app_config, target, Some(cluster)).await
        {
            while let Some(entry) = records.next().await {
                if let Ok(item) = entry {
                    visit(PlaylistItem::from(&item).header, &mut found);
                }
                if found.len() >= wanted_total {
                    break;
                }
            }
        }
    }
    found
}

/// The production opener: one header stream over the raw input records of one parent.
/// Hidden rows of a Stalker input from its persisted generation
/// files. The portal is never contacted: an operator must still be
/// able to show a channel after a rebuild removed it from the
/// published playlist, and the stored records are the only copy
/// that survives that removal.
async fn stalker_hidden_stream(
    app_config: &Arc<AppConfig>,
    input: &ConfigInput,
    cluster: XtreamCluster,
) -> Option<HiddenHeaderStream> {
    let stalker = input.stalker.as_ref()?;
    let portal_url = input.resolve_url(&input.url).ok()?;
    let identity = stalker.identity_fingerprint(&portal_url);
    let storage_dir = app_config.config.load().storage_dir.clone();
    let input_root = get_input_storage_path(&input.name, &storage_dir).await.ok()?;
    let storage_path = tuliprox_repository::get_stalker_storage_path(&input_root);
    let (manifest, found) =
        tuliprox_repository::stalker_generation_repository::readable_active_manifest(&storage_path, identity)
            .await
            .ok()?;
    if !found {
        return None;
    }
    let file = match cluster {
        XtreamCluster::Live => manifest.live.as_ref().map(|files| files.data.clone()),
        XtreamCluster::Video => manifest.vod.as_ref().map(|files| files.data.clone()),
        XtreamCluster::Series => manifest.series.as_ref().map(|files| files.roots.clone()),
    }?;
    // A manifest-referenced file that cannot be read leaves the
    // scan incomplete (no stream), so the empty result is never
    // cached as a complete catalog.
    let items = tuliprox_repository::load_stalker_items_at_existing(app_config, &file).await.ok()?;
    let input_name = Arc::clone(&input.name);
    Some(HiddenHeaderStream::new(
        <_ as futures::StreamExt>::boxed(futures::stream::iter(
            items.into_iter().map(move |item| Ok(PlaylistItem::from_stalker(&item, &input_name).header)),
        )),
        None,
    ))
}

fn production_hidden_opener(
    app_state: &Arc<AppState>,
) -> impl FnMut(Arc<ConfigInput>, XtreamCluster) -> Pin<Box<dyn Future<Output = Option<HiddenHeaderStream>> + Send>> {
    let app_state = Arc::clone(app_state);
    move |input: Arc<ConfigInput>, cluster: XtreamCluster| {
        let app_state = Arc::clone(&app_state);
        Box::pin(async move {
            let app_config = &app_state.app_config;
            // Every adapter keeps the producer skip counter beside
            // the mapped stream so the resolver can refuse to
            // cache a pass that silently skipped records.
            if input.input_type.is_m3u() {
                // Enabled aliases persist their own databases under
                // their runtime names: a hidden row that only exists
                // in an alias catalog must still resolve, so the
                // parent pass chains every enabled alias pass. Rows
                // resolve from every stream that opens; a missing
                // database (an alias that has not stored its first
                // playlist yet) marks the group incomplete through a
                // preset skip counter instead of discarding the
                // streams that opened, so the partial overlay is
                // served once but never cached as complete.
                let mut runtime_inputs: Vec<Arc<ConfigInput>> = vec![Arc::clone(&input)];
                if let Some(aliases) = input.get_enabled_aliases() {
                    runtime_inputs.extend(aliases.iter().map(|alias| Arc::new(input.as_input(alias))));
                }
                let mut streams = Vec::with_capacity(runtime_inputs.len());
                let mut skipped = Vec::with_capacity(runtime_inputs.len());
                for runtime_input in &runtime_inputs {
                    match iter_raw_m3u_input_playlist(app_config, runtime_input, Some(cluster)).await {
                        Some(records) => {
                            if let Some(counter) = records.skip_counter() {
                                skipped.push(counter);
                            }
                            streams.push(records);
                        }
                        None => skipped.push(Arc::new(std::sync::atomic::AtomicUsize::new(1))),
                    }
                }
                if streams.is_empty() {
                    return None;
                }
                Some(HiddenHeaderStream::new(
                    <_ as futures::StreamExt>::boxed(<_ as futures::StreamExt>::map(
                        <_ as futures::StreamExt>::flatten(futures::stream::iter(streams)),
                        |entry| entry.map(|record| PlaylistItem::from(&record).header),
                    )),
                    skipped,
                ))
            } else if input.input_type.is_xtream() {
                let records = iter_raw_xtream_input_playlist(app_config, &input, cluster).await?;
                let skipped = records.skip_counter();
                Some(HiddenHeaderStream::new(
                    <_ as futures::StreamExt>::boxed(<_ as futures::StreamExt>::map(records, |entry| {
                        entry.map(|record| PlaylistItem::from(&record).header)
                    })),
                    skipped,
                ))
            } else if input.is_media_server_with_plugins(&app_state.plugins) {
                let records = iter_media_server_input_playlist(app_config, &input).await?;
                let skipped = records.skip_counter();
                Some(HiddenHeaderStream::new(
                    <_ as futures::StreamExt>::boxed(<_ as futures::StreamExt>::map(records, |entry| {
                        entry.map(|record| PlaylistItem::from(&record).header)
                    })),
                    skipped,
                ))
            } else if input.input_type.is_stalker() {
                stalker_hidden_stream(app_config, &input, cluster).await
            } else {
                None
            }
        }) as Pin<Box<dyn Future<Output = Option<HiddenHeaderStream>> + Send>>
    }
}

/// Hidden items of a target listing for the explorer endpoint (`?explorer=true`).
pub(in crate::api::endpoints) async fn hidden_overlay_rows_for_explorer(
    app_state: &Arc<AppState>,
    target: &ConfigTarget,
    cluster: XtreamCluster,
) -> (Arc<Vec<PlaylistItemHeader>>, InputAliasMap) {
    let mut opener = production_hidden_opener(app_state);
    hidden_overlay_rows_with_opener(app_state, target, cluster, &mut opener).await
}

/// Hidden items of a target listing, with the input opener as the counting seam for tests.
///
/// A cache hit under a standing fingerprint costs two override revisions and one stat per
/// feeding input, and no input pass. A miss parses the override files once, resolves every
/// hidden id with one pass per parent input, and caches the rows before filter and
/// projection; the filter and the projection still run per request on the cached headers.
/// An empty result is cached under its fingerprint as well, so hidden ids that resolve
/// to nothing do not rescan the inputs on every listing. Concurrent misses of one key
/// coalesce through a per-key gate: waiters recheck the cache after the running resolve
/// stored its result and reuse it instead of scanning the inputs a second time. A resolve
/// that hit a read error or a missing input stream is served once but never cached, and
/// parents and fingerprint are recomputed after the gate wait, so an edit that lands
/// during the wait is resolved under its own fingerprint instead of the pre-edit one.
#[cfg(test)]
static PRE_GATE_REACHED: tokio::sync::Notify = tokio::sync::Notify::const_new();
/// The armed pre-gate checkpoint, scoped to one target name: only a
/// resolve for that target waits, so unrelated cold lookups in other
/// tests never block on this test's release.
#[cfg(test)]
static PRE_GATE: std::sync::Mutex<Option<(String, Arc<tokio::sync::Notify>)>> = std::sync::Mutex::new(None);

/// Holds one armed pre-gate checkpoint. Dropping it (including on
/// test panic unwind) disarms and releases any waiter, so no request
/// can stay parked on a checkpoint its test already left.
#[cfg(test)]
pub(super) struct PreGateCheckpoint {
    target_name: String,
}

#[cfg(test)]
impl Drop for PreGateCheckpoint {
    fn drop(&mut self) {
        let mut gate = PRE_GATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if gate.as_ref().is_some_and(|(name, _)| name == &self.target_name) {
            if let Some((_, release)) = gate.take() {
                release.notify_waiters();
            }
        }
    }
}

#[cfg(test)]
fn arm_pre_gate(target_name: &str) -> PreGateCheckpoint {
    let mut gate = PRE_GATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    *gate = Some((target_name.to_string(), Arc::new(tokio::sync::Notify::new())));
    PreGateCheckpoint { target_name: target_name.to_string() }
}

async fn hidden_overlay_rows_with_opener<O, Fut>(
    app_state: &Arc<AppState>,
    target: &ConfigTarget,
    cluster: XtreamCluster,
    opener: &mut O,
) -> (Arc<Vec<PlaylistItemHeader>>, InputAliasMap)
where
    O: FnMut(Arc<ConfigInput>, XtreamCluster) -> Fut,
    Fut: Future<Output = Option<HiddenHeaderStream>> + Send,
{
    let (mut parents, mut aliases, mut inputs_by_parent) = hidden_parents(app_state, target);
    let mut fingerprint = hidden_fingerprint(app_state, target, cluster, &parents, &inputs_by_parent, &aliases).await;
    let key = HiddenOverlayKey { target: target.name.clone(), cluster };
    let rows = if let Some(rows) = app_state.hidden_overlay_cached(&key, &fingerprint) {
        rows
    } else {
        // Test checkpoint: after the pre-gate fingerprint read and
        // before gate acquisition, so a test can edit overrides in
        // exactly the window the post-gate recheck must cover.
        #[cfg(test)]
        {
            let release = {
                let gate = PRE_GATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                gate.as_ref().filter(|(name, _)| name == &target.name).map(|(_, release)| Arc::clone(release))
            };
            if let Some(release) = release {
                PRE_GATE_REACHED.notify_one();
                release.notified().await;
            }
        }
        let registration = app_state.hidden_overlay_gate(&key);
        let guard = registration.gate().lock().await;
        // Overrides and inputs can change while waiting on the gate, and the
        // override files are only read after the wait: parents and fingerprint
        // must describe the files this resolve is about to read.
        (parents, aliases, inputs_by_parent) = hidden_parents(app_state, target);
        fingerprint = hidden_fingerprint(app_state, target, cluster, &parents, &inputs_by_parent, &aliases).await;
        let rows = if let Some(rows) = app_state.hidden_overlay_cached(&key, &fingerprint) {
            rows
        } else {
            let collected = collect_hidden_keys(app_state, target, &parents, cluster, &aliases).await;
            let read_revisions_match = read_revisions_match(&fingerprint, &collected);
            if collected.keys.is_empty() {
                let rows = Arc::new(Vec::new());
                if read_revisions_match {
                    store_hidden_overlay_if_unchanged(
                        app_state,
                        &key,
                        &fingerprint,
                        target,
                        cluster,
                        &parents,
                        &inputs_by_parent,
                        &aliases,
                        Vec::new(),
                    )
                    .await;
                }
                rows
            } else {
                let groups = group_hidden_keys(&collected.keys, &inputs_by_parent);
                let (mut resolved, complete, unresolved) = resolve_hidden_rows(groups, cluster, &aliases, opener).await;
                let target_resolved =
                    resolve_hidden_from_target(app_state, target, cluster, &aliases, unresolved).await;
                let cacheable = complete && target_resolved.is_empty();
                resolved.extend(target_resolved);
                if cacheable && read_revisions_match {
                    store_hidden_overlay_if_unchanged(
                        app_state,
                        &key,
                        &fingerprint,
                        target,
                        cluster,
                        &parents,
                        &inputs_by_parent,
                        &aliases,
                        resolved.clone(),
                    )
                    .await;
                }
                Arc::new(resolved)
            }
        };
        drop(guard);
        drop(registration);
        rows
    };
    (rows, aliases)
}

/// Whether the files that supplied the collected rows are exactly
/// the revisions the fingerprint was taken over. Cache only then:
/// a read that raced an edit can carry newer revisions than the
/// key, and caching it under the older key would serve torn rows
/// on a later matching fingerprint.
fn read_revisions_match(fingerprint: &HiddenOverlayFingerprint, collected: &CollectedHidden) -> bool {
    collected.complete
        && collected.target_revision.as_deref() == Some(fingerprint.target_revision.as_str())
        && fingerprint.inputs.iter().all(|input| {
            collected.input_revisions.get(&input.parent).map(String::as_str) == Some(input.override_revision.as_str())
        })
}

/// Stores a resolved overlay only while the fingerprint taken before the
/// override read and the input scan still stands. An edit or an input
/// rebuild that lands during the scan changes the fingerprint: the rows are
/// served once, but caching them would pin a torn snapshot under a
/// fingerprint a later revert can reproduce.
#[allow(clippy::too_many_arguments)]
async fn store_hidden_overlay_if_unchanged(
    app_state: &Arc<AppState>,
    key: &HiddenOverlayKey,
    fingerprint: &HiddenOverlayFingerprint,
    target: &ConfigTarget,
    cluster: XtreamCluster,
    parents: &[String],
    inputs_by_parent: &HashMap<String, Arc<ConfigInput>>,
    aliases: &InputAliasMap,
    rows: Vec<PlaylistItemHeader>,
) {
    let current = hidden_fingerprint(app_state, target, cluster, parents, inputs_by_parent, aliases).await;
    if current == *fingerprint {
        app_state.store_hidden_overlay(key.clone(), fingerprint.clone(), rows);
    }
}

#[cfg(test)]
async fn hidden_overlay_items_with_opener<O, Fut>(
    app_state: &Arc<AppState>,
    target: &ConfigTarget,
    cluster: XtreamCluster,
    filter: &ItemFilter<'_>,
    fields: &[ItemField],
    opener: &mut O,
    exclude: &HashSet<(String, &'static str, String)>,
) -> Vec<ItemRow>
where
    O: FnMut(Arc<ConfigInput>, XtreamCluster) -> Fut,
    Fut: Future<Output = Option<HiddenHeaderStream>> + Send,
{
    let (rows, aliases) = hidden_overlay_rows_with_opener(app_state, target, cluster, opener).await;
    // An item the stored target page already lists (hidden since
    // the last rebuild) must not appear a second time from the
    // overlay: the preset row stays the one listing entry.
    rows.iter()
        .filter(|header| !stored_item_key(*header, &aliases).is_some_and(|key| exclude.contains(&key)))
        .filter(|header| filter.matches(*header))
        .map(|header| project(header, fields, filter.epg, filter.aliases))
        .collect()
}

/// Stored target pass plus hidden overlay merge. The hidden rows
/// resolve before the stored pass opens its stream: the fallback
/// may reopen the target database, and a second read lock on the
/// same path would deadlock behind a queued writer while the
/// stored stream holds the first. Their key set also bounds the
/// matched-key tracking, so a full scan retains no per-record
/// keys. Without a stored target database there is no page to
/// merge into.
#[allow(clippy::too_many_arguments)]
async fn finish_target_page<R, F, Fut>(
    open_records: F,
    records_exist: bool,
    visible: impl Fn(&R) -> bool,
    app_state: &Arc<AppState>,
    target: &ConfigTarget,
    cluster: XtreamCluster,
    filter: &ItemFilter<'_>,
    fields: &[ItemField],
    window: PageWindow,
) -> Result<SourcePage, InspectError>
where
    R: StoredPlaylistRecord,
    F: FnOnce() -> Fut,
    Fut: Future<Output = Option<LockedReceiverStream<Result<R, TuliproxError>>>>,
{
    let (hidden_rows, hidden_aliases) = if records_exist {
        let mut opener = production_hidden_opener(app_state);
        hidden_overlay_rows_with_opener(app_state, target, cluster, &mut opener).await
    } else {
        (Arc::new(Vec::new()), InputAliasMap::from_inputs(&app_state.app_config.sources.load().inputs))
    };
    let track_intersection: Option<HashSet<(String, &'static str, String)>> = if hidden_rows.is_empty() {
        None
    } else {
        Some(hidden_rows.iter().filter_map(|header| stored_item_key(header, &hidden_aliases)).collect())
    };
    let records = open_records().await;
    let mut page = collect_stored_page_tracked(records, visible, filter, fields, window, track_intersection.as_ref())
        .await
        .map_err(|err| read_failure(&format!("target '{}'", target.name), &err))?;
    if let Some(page) = page.as_mut() {
        let exclude: HashSet<(String, &'static str, String)> = page.matched_keys.iter().cloned().collect();
        // An item the stored page already lists (hidden since the
        // last rebuild) must not appear a second time from the
        // overlay: the preset row stays the one listing entry.
        // Every hidden match counts toward the total, but only
        // matches inside the page window are projected.
        let preset_total = page.total_matched;
        let mut hidden_count = 0usize;
        for header in hidden_rows
            .iter()
            .filter(|header| !stored_item_key(*header, &hidden_aliases).is_some_and(|key| exclude.contains(&key)))
            .filter(|header| filter.matches(*header))
        {
            let position = preset_total + hidden_count;
            hidden_count += 1;
            if window.contains(position) {
                page.items.push(project(header, fields, filter.epg, filter.aliases));
            }
        }
        page.total_matched += hidden_count;
    }
    Ok(page)
}

async fn read_target_page(
    app_state: &Arc<AppState>,
    target: &ConfigTarget,
    query: &ValidatedItemsQuery,
    aliases: Option<&InputAliasMap>,
) -> Result<SourcePage, InspectError> {
    let output = if target.has_output(TargetType::Xtream) {
        TargetType::Xtream
    } else if target.has_output(TargetType::M3u) {
        TargetType::M3u
    } else {
        return Err(InspectError::bad_request(format!(
            "Target '{}' has no xtream or m3u output; its playlist is not stored",
            target.name
        )));
    };

    let lookup = if query.wants_epg() { Some(load_epg_lookup(app_state, target, output).await?) } else { None };
    let app_config = &app_state.app_config;
    // The stored pass records matched override keys for the hidden
    // overlay exclusion, so a target listing always carries the
    // alias map, not only when override ids are projected.
    let owned_aliases;
    let effective_aliases = if let Some(aliases) = aliases {
        aliases
    } else {
        owned_aliases = InputAliasMap::from_inputs(&app_config.sources.load().inputs);
        &owned_aliases
    };
    let filter = ItemFilter {
        needle: query.needle.as_ref(),
        search_fields: &query.search_fields,
        group: query.group.as_deref(),
        epg: lookup.as_ref(),
        epg_status: &query.epg_status,
        aliases: Some(effective_aliases),
    };
    let cluster = query.cluster;
    if output == TargetType::Xtream {
        // Existence is checked without opening the stream, so the
        // hidden fallback can finish before the stored pass locks
        // the target database for reading.
        let records_exist = match tuliprox_repository::xtream_get_storage_path(&app_config.config.load(), &target.name)
        {
            Some(storage) => tokio::fs::try_exists(tuliprox_repository::xtream_get_file_path(&storage, cluster))
                .await
                .unwrap_or(false),
            None => false,
        };
        let app_config_for_open = Arc::clone(app_config);
        let target_for_open = target.clone();
        finish_target_page(
            move || {
                let app_config = Arc::clone(&app_config_for_open);
                let target = target_for_open.clone();
                async move { iter_raw_xtream_target_playlist(&app_config, &target, cluster).await }
            },
            records_exist,
            |record: &XtreamPlaylistItem| visible_in_target_listing(cluster, record),
            app_state,
            target,
            cluster,
            &filter,
            &query.fields,
            query.window,
        )
        .await
    } else {
        let records_exist = match tuliprox_repository::get_target_storage_path(&app_config.config.load(), &target.name)
        {
            Some(target_path) => tokio::fs::try_exists(tuliprox_repository::m3u_get_file_path_for_db(&target_path))
                .await
                .unwrap_or(false),
            None => false,
        };
        let app_config_for_open = Arc::clone(app_config);
        let target_for_open = target.clone();
        finish_target_page(
            move || {
                let app_config = Arc::clone(&app_config_for_open);
                let target = target_for_open.clone();
                async move { iter_raw_m3u_target_playlist(&app_config, &target, Some(cluster)).await }
            },
            records_exist,
            |record: &M3uPlaylistItem| visible_in_target_listing(cluster, record),
            app_state,
            target,
            cluster,
            &filter,
            &query.fields,
            query.window,
        )
        .await
    }
}

async fn read_input_page(
    app_state: &Arc<AppState>,
    input: &ConfigInput,
    query: &ValidatedItemsQuery,
    aliases: Option<&InputAliasMap>,
) -> Result<SourcePage, InspectError> {
    let filter = ItemFilter {
        needle: query.needle.as_ref(),
        search_fields: &query.search_fields,
        group: query.group.as_deref(),
        epg: None,
        epg_status: &[],
        aliases,
    };
    let cluster = query.cluster;
    let app_config = &app_state.app_config;
    let page = if input.input_type.is_xtream() {
        let records = iter_raw_xtream_input_playlist(app_config, input, cluster).await;
        collect_stored_page(records, |_: &XtreamPlaylistItem| true, &filter, &query.fields, query.window).await
    } else if input.input_type.is_m3u() {
        let records = iter_raw_m3u_input_playlist(app_config, input, Some(cluster)).await;
        collect_stored_page(records, |_: &M3uPlaylistItem| true, &filter, &query.fields, query.window).await
    } else if input.is_media_server_with_plugins(&app_state.plugins) {
        // The stored media-server catalog is one file for every cluster: movies
        // carry `Video`, series roots `SeriesInfo` and episodes `Series`. Episode
        // rows stay hidden like in the target listing, so a series query returns
        // the series entries (`Series` cluster mapping of the catalog mapper).
        let records = iter_media_server_input_playlist(app_config, input).await;
        collect_stored_page(
            records,
            |record: &XtreamPlaylistItem| {
                record.xtream_cluster == cluster && visible_in_target_listing(cluster, record)
            },
            &filter,
            &query.fields,
            query.window,
        )
        .await
    } else {
        return Err(InspectError::bad_request(unsupported_input_message(input)));
    };
    page.map_err(|err| read_failure(&format!("input '{}'", input.name), &err))
}

/// Streams the stored media-server catalog of `input`.
///
/// The catalog is persisted as one `XtreamPlaylistItem` database keyed by UUID
/// (the layout `MediaServerDiskPlaylistSource` reads), so the Xtream backend
/// reads it and the cluster is taken from each record.
async fn iter_media_server_input_playlist(
    app_config: &AppConfig,
    input: &ConfigInput,
) -> Option<LockedReceiverStream<Result<XtreamPlaylistItem, TuliproxError>>> {
    let storage_dir = app_config.config.load().storage_dir.clone();
    let storage_path = get_input_storage_path(&input.name, &storage_dir).await.ok()?;
    let file_path = get_input_media_server_playlist_file_path(&storage_path, &input.name);
    iter_raw_playlist::<Xtream, UUIDType, _>(app_config, &file_path, |_| true).await
}

fn unsupported_input_message(input: &ConfigInput) -> String {
    format!(
        "Input '{}' has type '{}'; only xtream, m3u and media-server inputs have a stored playlist database to inspect",
        input.name, input.input_type
    )
}

/// The EPG channel ids of the target's EPG database for `output`.
async fn load_epg_lookup(
    app_state: &Arc<AppState>,
    target: &ConfigTarget,
    output: TargetType,
) -> Result<EpgLookup, InspectError> {
    let epg_path = get_epg_path_for_target_by_type(&app_state.app_config.config.load(), target, output);
    let Some(epg_path) = epg_path else {
        return Err(InspectError::bad_request(format!(
            "Target '{}' has no EPG database for its {output} output; epg_status cannot be evaluated",
            target.name
        )));
    };
    let keys =
        load_epg_keys(&app_state.epg_scans, &app_state.app_config.file_locks, &epg_path).await.map_err(|err| {
            error!("Failed to read the EPG database of target '{}': {err}", target.name);
            InspectError::internal("Failed to read the EPG database; see the server log")
        })?;
    Ok(EpgLookup::new(keys, target.epg_id_case()))
}

async fn run_items_query(app_state: &Arc<AppState>, query: ItemsQuery) -> Result<serde_json::Value, InspectError> {
    let query = ValidatedItemsQuery::parse(query)?;
    // Built once per request, and only when the request can need it: the projection and the search are the only
    // consumers of the override key.
    let aliases =
        query.wants_override_id().then(|| InputAliasMap::from_inputs(&app_state.app_config.sources.load().inputs));
    let to_json = |response: ItemsResponse<'_>| {
        serde_json::to_value(response)
            .map_err(|err| InspectError::internal(format!("Failed to encode response: {err}")))
    };
    match &query.source {
        SourceName::Target(name) => {
            let target = find_target_by_name(&app_state.app_config, name)
                .ok_or_else(|| InspectError::not_found(format!("Unknown target '{name}'")))?;
            let page = read_target_page(app_state, &target, &query, aliases.as_ref()).await?;
            to_json(ItemsResponse::new("target", name, &query, page))
        }
        SourceName::Input(name) => {
            let input = app_state
                .app_config
                .sources
                .load()
                .inputs
                .iter()
                .find(|input| input.name.as_ref() == name.as_str())
                .cloned()
                .ok_or_else(|| InspectError::not_found(format!("Unknown input '{name}'")))?;
            let page = read_input_page(app_state, &input, &query, aliases.as_ref()).await?;
            to_json(ItemsResponse::new("input", name, &query, page))
        }
    }
}

/// `GET /playlist/items`: stored records of one target or input, with paging, filter and field projection.
pub(super) async fn query_playlist_items(
    State(app_state): State<Arc<AppState>>,
    FormQuery(query): FormQuery<ItemsQuery>,
) -> axum::response::Response {
    respond(run_items_query(&app_state, query).await)
}

#[derive(Serialize)]
struct EpgAvailability {
    output: TargetType,
    available: bool,
}

#[derive(Serialize)]
struct TargetSummary<'a> {
    id: u16,
    name: &'a str,
    outputs: Vec<TargetType>,
    epg: Vec<EpgAvailability>,
}

#[derive(Serialize)]
struct InputSummary<'a> {
    id: u16,
    name: &'a str,
    input_type: InputType,
    /// Clusters whose stored records can be queried; empty when the input type has no stored playlist database.
    clusters: &'static [&'static str],
}

#[derive(Serialize)]
struct SourcesResponse<'a> {
    targets: Vec<TargetSummary<'a>>,
    inputs: Vec<InputSummary<'a>>,
}

const QUERYABLE_CLUSTERS: &[&str] = &["live", "video", "series"];

/// A media-server catalog holds movies and series only; there are no live channels.
const MEDIA_SERVER_QUERYABLE_CLUSTERS: &[&str] = &["video", "series"];

fn summarize_input<'a>(input: &'a ConfigInput, plugins: &impl shared::model::PluginHost) -> InputSummary<'a> {
    let clusters = if input.is_media_server_with_plugins(plugins) {
        MEDIA_SERVER_QUERYABLE_CLUSTERS
    } else if input.input_type.is_xtream() || input.input_type.is_m3u() {
        QUERYABLE_CLUSTERS
    } else {
        &[]
    };
    InputSummary { id: input.id, name: &input.name, input_type: input.input_type, clusters }
}

fn summarize_target<'a>(config: &crate::model::Config, target: &'a ConfigTarget) -> TargetSummary<'a> {
    let outputs: Vec<TargetType> = target.output.iter().map(TargetType::from).collect();
    let epg = outputs
        .iter()
        .copied()
        .filter(|output| output.supports_epg())
        .map(|output| EpgAvailability {
            output,
            available: get_epg_path_for_target_by_type(config, target, output).is_some(),
        })
        .collect();
    TargetSummary { id: target.id, name: &target.name, outputs, epg }
}

/// `GET /playlist/sources`: the targets and inputs whose stored playlists can be inspected.
pub(super) async fn list_playlist_sources(State(app_state): State<Arc<AppState>>) -> axum::response::Response {
    let sources = app_state.app_config.sources.load();
    let config = app_state.app_config.config.load();
    let response = SourcesResponse {
        targets: sources
            .sources
            .iter()
            .flat_map(|source| &source.targets)
            .map(|target| summarize_target(&config, target))
            .collect(),
        inputs: sources.inputs.iter().map(|input| summarize_input(input, &app_state.plugins)).collect(),
    };
    axum::Json(response).into_response()
}

/// Whether a stored playlist record is a live channel visible to `user`.
pub(in crate::api::endpoints) fn is_live_record_visible<R>(record: &R, user: &ProxyUserCredentials) -> bool
where
    R: StoredPlaylistRecord,
    for<'a> shared::model::PlaylistItem: From<&'a R>,
{
    record.item_type().is_cluster(XtreamCluster::Live)
        && user.allows_item_type(record.item_type())
        && crate::api::endpoints::hls_api::user_allows_entry_filter(user, record)
}

fn match_live_channel<R>(
    record: &R,
    user: &ProxyUserCredentials,
    group: Option<&str>,
    needle: Option<&CaseInsensitiveNeedle>,
    is_group_fn: &impl Fn(u32) -> bool,
) -> Option<shared::model::UserChannelDto>
where
    R: StoredPlaylistRecord,
    for<'a> shared::model::PlaylistItem: From<&'a R>,
{
    if group.is_some_and(|g| record.group() != g) {
        return None;
    }
    if let Some(needle) = needle {
        let matched = needle.is_in(record.name())
            || needle.is_in(record.title())
            || needle.is_in(record.group())
            || needle.is_in(record.epg_channel_id().unwrap_or_default());
        if !matched {
            return None;
        }
    }
    if !is_live_record_visible(record, user) {
        return None;
    }
    let vid = record.virtual_id();
    Some(shared::model::UserChannelDto {
        virtual_id: vid,
        name: record.name().to_string(),
        group: record.group().to_string(),
        epg_channel_id: record.epg_channel_id().map(str::to_string),
        is_group: is_group_fn(vid),
    })
}

async fn load_is_group_predicate(app_state: &AppState, target: &ConfigTarget) -> impl Fn(u32) -> bool {
    let failover_groups = if tuliprox_repository::target_stream_item::failover_groups_enabled(target) {
        Some(app_state.playlists.failover_groups.get_or_load(&app_state.app_config, &app_state.playlists, target).await)
    } else {
        None
    };
    move |v: u32| failover_groups.as_ref().is_some_and(|fg| fg.groups.contains_key(&shared::model::VirtualId::new(v)))
}

fn push_live_channel<R>(
    channels: &mut Vec<shared::model::UserChannelDto>,
    record: &R,
    user: &ProxyUserCredentials,
    group: Option<&str>,
    needle: Option<&CaseInsensitiveNeedle>,
    is_group_fn: &impl Fn(u32) -> bool,
    limit: usize,
) -> bool
where
    R: StoredPlaylistRecord,
    for<'a> shared::model::PlaylistItem: From<&'a R>,
{
    if channels.len() >= limit {
        return false;
    }
    if let Some(dto) = match_live_channel(record, user, group, needle, is_group_fn) {
        channels.push(dto);
    }
    channels.len() < limit
}

/// Reads live channels of `target` visible under `user`'s content filter, matching optional `search` and `group`.
pub(in crate::api::endpoints) async fn query_target_user_live_channels(
    app_state: &AppState,
    target: &ConfigTarget,
    user: &ProxyUserCredentials,
    search: Option<&str>,
    group: Option<&str>,
    limit: usize,
) -> Result<Vec<shared::model::UserChannelDto>, TuliproxError> {
    if !user.allows_cluster(XtreamCluster::Live) {
        return Ok(Vec::new());
    }

    let app_config = &app_state.app_config;
    let needle = CaseInsensitiveNeedle::new(search);
    let is_group_fn = load_is_group_predicate(app_state, target).await;
    let mut channels = Vec::new();

    let mut in_memory = false;
    {
        let playlists = app_state.playlists.data.read().await;
        if let Some(storage) = playlists.get(target.name.as_str()) {
            if let Some(tree) = &storage.m3u {
                in_memory = true;
                for (_, record) in tree {
                    if !push_live_channel(&mut channels, record, user, group, needle.as_ref(), &is_group_fn, limit) {
                        break;
                    }
                }
            } else if let Some(x_storage) = &storage.xtream {
                in_memory = true;
                let (tree, _) = x_storage.get_cluster(XtreamCluster::Live);
                for (_, record) in tree {
                    if !push_live_channel(&mut channels, record, user, group, needle.as_ref(), &is_group_fn, limit) {
                        break;
                    }
                }
            }
        }
    }

    if in_memory {
        return Ok(channels);
    }

    if target.has_output(TargetType::Xtream) {
        if let Some(records) = iter_raw_xtream_target_playlist(app_config, target, XtreamCluster::Live).await {
            drain_records(records, |record: XtreamPlaylistItem| {
                if push_live_channel(&mut channels, &record, user, group, needle.as_ref(), &is_group_fn, limit) {
                    ControlFlow::Continue(())
                } else {
                    ControlFlow::Break(())
                }
            })
            .await?;
        }
    } else if let Some(records) = iter_raw_m3u_target_playlist(app_config, target, Some(XtreamCluster::Live)).await {
        drain_records(records, |record: M3uPlaylistItem| {
            if push_live_channel(&mut channels, &record, user, group, needle.as_ref(), &is_group_fn, limit) {
                ControlFlow::Continue(())
            } else {
                ControlFlow::Break(())
            }
        })
        .await?;
    }

    Ok(channels)
}

/// Finds one live channel with `vid` in `target` visible to `user`.
pub(in crate::api::endpoints) async fn find_target_user_live_channel(
    app_state: &AppState,
    target: &ConfigTarget,
    user: &ProxyUserCredentials,
    vid: u32,
) -> Result<Option<shared::model::UserChannelDto>, TuliproxError> {
    if !user.allows_cluster(XtreamCluster::Live) {
        return Ok(None);
    }
    let is_group_fn = load_is_group_predicate(app_state, target).await;

    match tuliprox_repository::load_target_playlist_item(
        vid,
        &app_state.app_config,
        &app_state.playlists,
        target,
        Some(XtreamCluster::Live),
    )
    .await
    {
        Some(tuliprox_repository::LoadedTargetPlaylistItem::Xtream(record)) => {
            Ok(match_live_channel(&record, user, None, None, &is_group_fn))
        }
        Some(tuliprox_repository::LoadedTargetPlaylistItem::M3u(record)) => {
            Ok(match_live_channel(&record, user, None, None, &is_group_fn))
        }
        None => Ok(None),
    }
}

#[cfg(test)]
pub(in crate::api::endpoints::v1_api_playlist) mod tests;
