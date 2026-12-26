//! Movie and series catalog of the caller under `/api/v1/me/catalog`.
//!
//! Every answer is built from the caller target's stored playlist: the
//! in-memory target cache when present, otherwise the target B+Tree files,
//! read record by record. Only a details request with `load=true` contacts
//! the provider, through the shared Xtream stream-info path. A title is visible only
//! when the caller's clusters, chosen groups and content filter allow it; hidden titles answer as absent.

use crate::{
    api::{
        auth_middleware::ApiUserContext,
        endpoints::{
            hls_api::user_allows_entry_filter,
            me_catalog_query::{CatalogOrder, CatalogSearch, CatalogSearchField, CatalogSort, SortedPageBuilder},
            v1_api_playlist::{inspect_common::CaseInsensitiveNeedle, items::StoredPlaylistRecord},
            xmltv_api::rewrite_epg_resource_icon,
            xtream_api::{load_m3u_vod_info_from_provider, load_stream_info_from_provider},
        },
        model::AppState,
    },
    model::ConfigTarget,
};
use axum::{
    extract::{Path, Query, State},
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use shared::{
    error::TuliproxError,
    model::{
        CatalogDetailsDto, CatalogEpisodeDto, CatalogGroupDto, CatalogSeasonDto, CatalogSeriesDetailsDto,
        CatalogTitleDto, CatalogTitlePageDto, ClusterFlags, M3uPlaylistItem, PlaylistItem, PlaylistItemType,
        StreamProperties, TargetType, XtreamCluster, XtreamPlaylistItem,
    },
    utils::{concat_path_leading_slash, extract_year, normalize_container_extension},
};
use std::{
    cmp::{Ordering, Reverse},
    collections::{BinaryHeap, HashMap, HashSet},
    sync::Arc,
};
use tuliprox_core::model::{ProxyUserCredentials, VodCatalogueSources};
use tuliprox_repository::{
    iter_raw_m3u_target_playlist, iter_raw_xtream_target_playlist, load_target_playlist_item, user_get_bouquet_filter,
    LoadedTargetPlaylistItem, LockedReceiverStream, TargetPlaylistStorage, UserBouquetFilter,
};

const DEFAULT_LIMIT: usize = 60;
const MAX_LIMIT: usize = 200;
const NEWEST_DEFAULT_LIMIT: usize = 20;
const NEWEST_MAX_LIMIT: usize = 50;

pub(super) fn error_response(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({ "error": code }))).into_response()
}

pub(super) fn forbidden() -> Response { error_response(StatusCode::FORBIDDEN, "forbidden") }

fn not_found() -> Response { error_response(StatusCode::NOT_FOUND, "not_found") }

/// The catalog side of one request: movies or series of the caller target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CatalogKind {
    Movies,
    Series,
}

impl CatalogKind {
    pub(super) const fn cluster(self) -> XtreamCluster {
        match self {
            Self::Movies => XtreamCluster::Video,
            Self::Series => XtreamCluster::Series,
        }
    }

    pub(super) fn accepts(self, item_type: PlaylistItemType) -> bool {
        match self {
            Self::Movies => item_type.is_video(),
            Self::Series => item_type.is_series_info(),
        }
    }
}

/// Whether every input of the target leaves `cluster` out.
pub(super) fn target_skips_cluster(app_state: &AppState, target_name: &str, cluster: XtreamCluster) -> bool {
    let flag = match cluster {
        XtreamCluster::Live => ClusterFlags::Live,
        XtreamCluster::Video => ClusterFlags::Vod,
        XtreamCluster::Series => ClusterFlags::Series,
    };
    app_state.app_config.skipped_playlist_clusters(target_name).contains(flag)
}

/// Groups the caller chose for `cluster` of the output the catalog is read from, `None` for all.
pub(super) async fn chosen_groups(
    app_state: &AppState,
    api_user: &ApiUserContext,
    cluster: XtreamCluster,
) -> Option<UserBouquetFilter> {
    // The M3U selection keeps the groups of every item type under `Live`.
    let (output, cluster) = if api_user.target.has_output(TargetType::Xtream) {
        (TargetType::Xtream, cluster)
    } else {
        (TargetType::M3u, XtreamCluster::Live)
    };
    user_get_bouquet_filter(&app_state.app_config, &api_user.user.username, output, cluster).await
}

/// Visibility of the caller for one catalog kind: cluster rights, the target
/// cluster skip, the chosen groups and the content filter of the user.
pub(super) struct CatalogAccess<'a> {
    user: &'a ProxyUserCredentials,
    kind: CatalogKind,
    target_skips: bool,
    groups: Option<UserBouquetFilter>,
    /// Inputs whose films the Xtream output lists; `None` for series.
    film_sources: Option<VodCatalogueSources>,
}

impl<'a> CatalogAccess<'a> {
    pub(super) async fn new(app_state: &AppState, api_user: &'a ApiUserContext, kind: CatalogKind) -> Self {
        Self {
            user: &api_user.user,
            kind,
            target_skips: target_skips_cluster(app_state, &api_user.target.name, kind.cluster()),
            groups: chosen_groups(app_state, api_user, kind.cluster()).await,
            film_sources: (kind == CatalogKind::Movies)
                .then(|| app_state.app_config.vod_catalogue_sources(&api_user.target.name)),
        }
    }

    fn lists_input(&self, input_name: &str) -> bool {
        self.film_sources.as_ref().is_none_or(|sources| sources.owner_of(input_name).is_some())
    }

    pub(super) const fn cluster(&self) -> XtreamCluster { self.kind.cluster() }

    pub(super) fn cluster_allowed(&self) -> bool { !self.target_skips && self.user.allows_cluster(self.kind.cluster()) }
}

/// Whether `record` may be seen by this caller, optionally under a group and search text.
/// With `needle_in_group`, the search text also matches the group name.
fn visible<R>(
    access: &CatalogAccess<'_>,
    record: &R,
    group: Option<&str>,
    needle: Option<&CaseInsensitiveNeedle>,
    needle_in_group: bool,
) -> bool
where
    R: StoredPlaylistRecord,
    for<'a> PlaylistItem: From<&'a R>,
{
    if !access.cluster_allowed() {
        return false;
    }
    let item_type = record.item_type();
    if !access.kind.accepts(item_type) || !access.user.allows_item_type(item_type) {
        return false;
    }
    if group.is_some_and(|group| record.group() != group) {
        return false;
    }
    if access.groups.as_ref().is_some_and(|groups| !groups.allows(record.group())) {
        return false;
    }
    if let Some(needle) = needle {
        let matched = needle.is_in(record.name())
            || needle.is_in(record.title())
            || (needle_in_group && needle.is_in(record.group()));
        if !matched {
            return false;
        }
    }
    access.user.t_filter.is_none() || user_allows_entry_filter(access.user, record)
}

#[derive(Clone)]
pub(super) enum CatalogRecord {
    Xtream(XtreamPlaylistItem),
    M3u(M3uPlaylistItem),
}

/// Borrowed view of one stored record; reading it never copies the record.
#[derive(Clone, Copy)]
pub(super) enum CatalogRecordRef<'a> {
    Xtream(&'a XtreamPlaylistItem),
    M3u(&'a M3uPlaylistItem),
}

// Copies the borrowed view; used only for a record the caller keeps.
impl<'a> From<CatalogRecordRef<'a>> for CatalogRecord {
    fn from(view: CatalogRecordRef<'a>) -> Self {
        match view {
            CatalogRecordRef::Xtream(item) => Self::Xtream(item.clone()),
            CatalogRecordRef::M3u(item) => Self::M3u(item.clone()),
        }
    }
}

impl<'a> CatalogRecordRef<'a> {
    pub(super) fn virtual_id(&self) -> u32 {
        match self {
            Self::Xtream(item) => item.virtual_id.get(),
            Self::M3u(item) => item.virtual_id.get(),
        }
    }

    pub(super) fn name(&self) -> &'a str {
        match self {
            Self::Xtream(item) => &item.name,
            Self::M3u(item) => &item.name,
        }
    }

    pub(super) fn title(&self) -> &'a str {
        let (title, name) = match self {
            Self::Xtream(item) => (item.title.as_ref(), item.name.as_ref()),
            Self::M3u(item) => (item.title.as_ref(), item.name.as_ref()),
        };
        if title.is_empty() {
            name
        } else {
            title
        }
    }

    pub(super) fn group(&self) -> &'a str {
        match self {
            Self::Xtream(item) => &item.group,
            Self::M3u(item) => &item.group,
        }
    }

    pub(super) fn logo(&self) -> &'a str {
        match self {
            Self::Xtream(item) => &item.logo,
            Self::M3u(item) => &item.logo,
        }
    }

    pub(super) fn logo_small(&self) -> &'a str {
        match self {
            Self::Xtream(item) => &item.logo_small,
            Self::M3u(item) => &item.logo_small,
        }
    }

    pub(super) fn time_shift(&self) -> &'a str {
        match self {
            Self::Xtream(_) => "",
            Self::M3u(item) => &item.time_shift,
        }
    }

    pub(super) fn epg_channel_id(&self) -> Option<&'a str> {
        match self {
            Self::Xtream(item) => item.epg_channel_id.as_deref(),
            Self::M3u(item) => item.epg_channel_id.as_deref(),
        }
    }

    pub(super) fn channel_no(&self) -> u32 {
        match self {
            Self::Xtream(item) => item.channel_no,
            Self::M3u(item) => item.chno,
        }
    }

    pub(super) fn item_type(&self) -> PlaylistItemType {
        match self {
            Self::Xtream(item) => item.item_type,
            Self::M3u(item) => item.item_type,
        }
    }

    pub(super) fn properties(&self) -> Option<&'a StreamProperties> {
        match self {
            Self::Xtream(item) => item.additional_properties.as_ref(),
            Self::M3u(item) => item.additional_properties.as_ref(),
        }
    }

    /// The stored `added` value as unix seconds, when it reads as a number.
    pub(super) fn added_seconds(&self) -> Option<i64> { catalog_added(self.properties())?.trim().parse::<i64>().ok() }

    /// The genre text stored in the details of this record.
    pub(super) fn genre(&self) -> Option<&'a str> {
        match self.properties()? {
            StreamProperties::Video(video) => video.details.as_ref().and_then(|details| details.genre.as_deref()),
            StreamProperties::Series(series) => series.genre.as_deref(),
            _ => None,
        }
    }

    /// Whether this record may be seen by the caller, optionally under a group and search text.
    pub(super) fn matches(
        &self,
        access: &CatalogAccess<'_>,
        group: Option<&str>,
        needle: Option<&CaseInsensitiveNeedle>,
        needle_in_group: bool,
    ) -> bool {
        match self {
            Self::Xtream(item) => {
                access.lists_input(&item.input_name) && visible(access, *item, group, needle, needle_in_group)
            }
            Self::M3u(item) => {
                access.lists_input(&item.input_name) && visible(access, *item, group, needle, needle_in_group)
            }
        }
    }

    fn record_visible(&self, access: &CatalogAccess<'_>) -> bool { self.matches(access, None, None, true) }
}

impl CatalogRecord {
    /// The borrowed view of this record.
    pub(super) fn view(&self) -> CatalogRecordRef<'_> {
        match self {
            Self::Xtream(item) => CatalogRecordRef::Xtream(item),
            Self::M3u(item) => CatalogRecordRef::M3u(item),
        }
    }

    pub(super) fn virtual_id(&self) -> u32 { self.view().virtual_id() }

    pub(super) fn name(&self) -> &str { self.view().name() }

    pub(super) fn title(&self) -> &str { self.view().title() }

    pub(super) fn group(&self) -> &str { self.view().group() }

    pub(super) fn logo(&self) -> &str { self.view().logo() }

    pub(super) fn logo_small(&self) -> &str { self.view().logo_small() }

    pub(super) fn time_shift(&self) -> &str { self.view().time_shift() }

    pub(super) fn epg_channel_id(&self) -> Option<&str> { self.view().epg_channel_id() }

    pub(super) fn channel_no(&self) -> u32 { self.view().channel_no() }

    pub(super) fn properties(&self) -> Option<&StreamProperties> { self.view().properties() }

    fn record_visible(&self, access: &CatalogAccess<'_>) -> bool { self.view().record_visible(access) }

    fn to_xtream_item(&self) -> XtreamPlaylistItem {
        match self {
            Self::Xtream(item) => item.clone(),
            Self::M3u(item) => XtreamPlaylistItem::from(&PlaylistItem::from(item)),
        }
    }
}

impl<'a, 'b> From<&'b CatalogRecordRef<'a>> for PlaylistItem {
    fn from(view: &'b CatalogRecordRef<'a>) -> Self {
        match view {
            CatalogRecordRef::Xtream(item) => PlaylistItem::from(*item),
            CatalogRecordRef::M3u(item) => PlaylistItem::from(*item),
        }
    }
}

impl From<&CatalogRecord> for PlaylistItem {
    fn from(record: &CatalogRecord) -> Self { PlaylistItem::from(&record.view()) }
}

/// Accumulates one page: skips `offset` matches, then keeps up to `limit`
/// records and reports whether one more match follows.
struct PageBuilder {
    skip: usize,
    limit: usize,
    records: Vec<CatalogRecord>,
    has_more: bool,
}

impl PageBuilder {
    fn new(offset: usize, limit: usize) -> Self {
        Self { skip: offset, limit, records: Vec::with_capacity(limit.min(DEFAULT_LIMIT)), has_more: false }
    }

    /// Takes one matching record; `false` ends the scan. Only a record kept
    /// on the page is copied.
    fn take(&mut self, view: CatalogRecordRef<'_>) -> bool {
        if self.skip > 0 {
            self.skip -= 1;
            return true;
        }
        if self.records.len() >= self.limit {
            self.has_more = true;
            return false;
        }
        self.records.push(CatalogRecord::from(view));
        true
    }
}

/// Accumulates group counts in first-appearance (playlist) order.
#[derive(Default)]
struct GroupBuilder {
    groups: Vec<CatalogGroupDto>,
    index: HashMap<String, usize>,
}

impl GroupBuilder {
    fn add(&mut self, group: &str) {
        if let Some(&index) = self.index.get(group) {
            if let Some(entry) = self.groups.get_mut(index) {
                entry.count += 1;
            }
        } else {
            self.index.insert(group.to_string(), self.groups.len());
            self.groups.push(CatalogGroupDto { group: group.to_string(), count: 1 });
        }
    }
}

/// Memory reads prefer the Xtream tree when the target has an Xtream output, like the file reads.
fn prefer_xtream_source(target: &ConfigTarget) -> bool { target.has_output(TargetType::Xtream) }

fn walk_memory_xtream<V>(storage: &tuliprox_repository::PlaylistXtreamStorage, cluster: XtreamCluster, visit: &mut V)
where
    V: FnMut(CatalogRecordRef<'_>) -> bool,
{
    let (tree, order) = storage.get_cluster(cluster);
    for (_, key) in order {
        let Some(record) = tree.query(key) else { continue };
        if !visit(CatalogRecordRef::Xtream(record)) {
            break;
        }
    }
}

fn walk_memory_m3u<V>(tree: &tuliprox_repository::bplustree::BPlusTree<u32, M3uPlaylistItem>, visit: &mut V)
where
    V: FnMut(CatalogRecordRef<'_>) -> bool,
{
    // The in-memory M3U tree has no order list; playlist order is its source ordinal.
    let mut keys: Vec<(u32, u32)> = tree.iter().map(|(key, record)| (record.source_ordinal, *key)).collect();
    keys.sort_unstable();
    for (_, key) in &keys {
        let Some(record) = tree.query(key) else { continue };
        if !visit(CatalogRecordRef::M3u(record)) {
            break;
        }
    }
}

async fn walk_stream<R, V>(
    mut records: LockedReceiverStream<Result<R, TuliproxError>>,
    mut visit: V,
    convert: impl Fn(R) -> CatalogRecord,
) -> Result<(), TuliproxError>
where
    V: FnMut(CatalogRecordRef<'_>) -> bool,
{
    while let Some(entry) = records.next().await {
        let record = convert(entry?);
        if !visit(record.view()) {
            break;
        }
    }
    Ok(())
}

/// Walks the stored records of one cluster of the caller target in playlist
/// order. `visit` gets the borrowed view of each record and returns `false`
/// to stop the walk; it copies only a record it keeps. The preferred memory
/// tree is used when the target playlist is cached, otherwise the stored
/// target files are streamed record by record.
pub(super) async fn scan_catalog_records<V>(
    app_state: &AppState,
    api_user: &ApiUserContext,
    cluster: XtreamCluster,
    mut visit: V,
) -> Result<(), TuliproxError>
where
    V: FnMut(CatalogRecordRef<'_>) -> bool,
{
    {
        let playlists = app_state.playlists.data.read().await;
        if let Some(storage) = playlists.get(api_user.target.name.as_str()) {
            if prefer_xtream_source(&api_user.target) {
                if let Some(xtream_storage) = &storage.xtream {
                    walk_memory_xtream(xtream_storage, cluster, &mut visit);
                    return Ok(());
                }
                if let Some(tree) = &storage.m3u {
                    walk_memory_m3u(tree, &mut visit);
                    return Ok(());
                }
            } else {
                if let Some(tree) = &storage.m3u {
                    walk_memory_m3u(tree, &mut visit);
                    return Ok(());
                }
                if let Some(xtream_storage) = &storage.xtream {
                    walk_memory_xtream(xtream_storage, cluster, &mut visit);
                    return Ok(());
                }
            }
        }
    }
    if api_user.target.has_output(TargetType::Xtream) {
        if let Some(records) = iter_raw_xtream_target_playlist(&app_state.app_config, &api_user.target, cluster).await {
            walk_stream(records, visit, CatalogRecord::Xtream).await?;
        }
    } else if let Some(records) =
        iter_raw_m3u_target_playlist(&app_state.app_config, &api_user.target, Some(cluster)).await
    {
        walk_stream(records, visit, CatalogRecord::M3u).await?;
    }
    Ok(())
}

/// Reads one page from the caller target: the preferred memory tree first,
/// otherwise the stored target files record by record.
async fn scan_page(
    app_state: &AppState,
    api_user: &ApiUserContext,
    access: &CatalogAccess<'_>,
    accepts: impl Fn(CatalogRecordRef<'_>) -> bool,
    mut builder: PageBuilder,
) -> Result<(Vec<CatalogRecord>, bool), TuliproxError> {
    scan_catalog_records(app_state, api_user, access.cluster(), |view| !accepts(view) || builder.take(view)).await?;
    Ok((builder.records, builder.has_more))
}

/// Reads one page of the sorted titles: the scan finds its ids, then only the records of the page are loaded.
async fn scan_sorted_page(
    app_state: &AppState,
    api_user: &ApiUserContext,
    access: &CatalogAccess<'_>,
    accepts: impl Fn(CatalogRecordRef<'_>) -> bool,
    mut builder: SortedPageBuilder,
) -> Result<(Vec<CatalogRecord>, bool), TuliproxError> {
    scan_catalog_records(app_state, api_user, access.cluster(), |view| {
        if accepts(view) {
            builder.take(view);
        }
        true
    })
    .await?;
    let (ids, has_more) = builder.finish();
    let mut records = Vec::with_capacity(ids.len());
    for virtual_id in ids {
        // An update may have replaced the playlist since the scan.
        if let Some(record) = load_record(app_state, api_user, virtual_id, access.kind).await {
            if record.record_visible(access) && accepts(record.view()) {
                records.push(record);
            }
        }
    }
    Ok((records, has_more))
}

/// Counts the visible titles per group of the caller target, in playlist order.
async fn scan_groups(
    app_state: &AppState,
    api_user: &ApiUserContext,
    access: &CatalogAccess<'_>,
) -> Result<Vec<CatalogGroupDto>, TuliproxError> {
    let mut builder = GroupBuilder::default();
    scan_catalog_records(app_state, api_user, access.cluster(), |view| {
        if view.matches(access, None, None, true) {
            builder.add(view.group());
        }
        true
    })
    .await?;
    Ok(builder.groups)
}

/// One of the newest titles kept while scanning, ordered by the stored
/// `added` value, then by virtual id.
struct NewestEntry {
    added: i64,
    record: CatalogRecord,
}

impl NewestEntry {
    fn key(&self) -> (i64, u32) { (self.added, self.record.virtual_id()) }
}

impl PartialEq for NewestEntry {
    fn eq(&self, other: &Self) -> bool { self.key() == other.key() }
}

impl Eq for NewestEntry {}

impl PartialOrd for NewestEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> { Some(self.cmp(other)) }
}

impl Ord for NewestEntry {
    fn cmp(&self, other: &Self) -> Ordering { self.key().cmp(&other.key()) }
}

/// Keeps only the newest `limit` records in a bounded min-heap: the smallest
/// kept pair on top, replaced whenever a newer record arrives. Records
/// without a readable `added` value are skipped.
struct NewestBuilder {
    limit: usize,
    heap: BinaryHeap<Reverse<NewestEntry>>,
}

impl NewestBuilder {
    fn new(limit: usize) -> Self { Self { limit, heap: BinaryHeap::with_capacity(limit) } }

    /// Takes one visible record; the scan always continues to the end. The
    /// record is copied only when it enters the heap.
    fn take(&mut self, view: CatalogRecordRef<'_>) -> bool {
        let Some(added) = view.added_seconds() else { return true };
        let key = (added, view.virtual_id());
        let enters = self.heap.len() < self.limit || self.heap.peek().is_some_and(|smallest| key > smallest.0.key());
        if enters {
            if self.heap.len() >= self.limit {
                let _ = self.heap.pop();
            }
            self.heap.push(Reverse(NewestEntry { added, record: CatalogRecord::from(view) }));
        }
        true
    }

    /// The kept records, newest first; equal times keep the higher virtual id first.
    fn records(self) -> Vec<CatalogRecord> {
        let mut entries: Vec<NewestEntry> = self.heap.into_iter().map(|entry| entry.0).collect();
        entries.sort_unstable_by_key(|entry| Reverse(entry.key()));
        entries.into_iter().map(|entry| entry.record).collect()
    }
}

/// Reads the newest visible titles of the caller target, keeping only the
/// best `limit` records while scanning.
async fn scan_newest(
    app_state: &AppState,
    api_user: &ApiUserContext,
    access: &CatalogAccess<'_>,
    limit: usize,
) -> Result<Vec<CatalogRecord>, TuliproxError> {
    let mut builder = NewestBuilder::new(limit);
    scan_catalog_records(app_state, api_user, access.cluster(), |view| {
        if !view.matches(access, None, None, true) {
            return true;
        }
        builder.take(view)
    })
    .await?;
    Ok(builder.records())
}

const RELATED_LIMIT: usize = 20;

/// The genre names of one stored genre text.
fn genre_names(text: &str) -> impl Iterator<Item = &str> + Clone {
    text.split([',', '/', '|', ';', '&', '\u{60c}', '\u{3001}', '\u{ff0c}'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
}

/// The genre names of one stored genre text, lowercased for comparison.
fn parse_genres(text: &str) -> HashSet<String> { genre_names(text).map(str::to_lowercase).collect() }

/// One related title kept while scanning. The better title compares greater:
/// more shared genres first, then the higher rating, then playlist order.
/// Titles that are only in the same group share no genre, so they come last.
struct RelatedEntry {
    shared: usize,
    rating_bits: u64,
    order: usize,
    record: CatalogRecord,
}

impl RelatedEntry {
    fn key(&self) -> (usize, u64, Reverse<usize>) { (self.shared, self.rating_bits, Reverse(self.order)) }
}

impl PartialEq for RelatedEntry {
    fn eq(&self, other: &Self) -> bool { self.key() == other.key() }
}

impl Eq for RelatedEntry {}

impl PartialOrd for RelatedEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> { Some(self.cmp(other)) }
}

impl Ord for RelatedEntry {
    fn cmp(&self, other: &Self) -> Ordering { self.key().cmp(&other.key()) }
}

/// The title that related ones are looked up for.
struct RelatedTarget {
    virtual_id: u32,
    genres: HashSet<String>,
    group: String,
}

impl RelatedTarget {
    /// The number of genres a title shares with the target. Many providers name no genre in
    /// their lists: when one of the two has none, being in the same group is enough.
    fn shared_genres(&self, view: CatalogRecordRef<'_>) -> Option<usize> {
        let names = genre_names(view.genre().unwrap_or_default());
        if self.genres.is_empty() || names.clone().next().is_none() {
            return (view.group() == self.group).then_some(0);
        }
        // Compared letter by letter: a scan reads every title and copies none of their genres.
        let shares =
            |genre: &&String| names.clone().any(|name| name.chars().flat_map(char::to_lowercase).eq(genre.chars()));
        Some(self.genres.iter().filter(shares).count()).filter(|shared| *shared > 0)
    }
}

/// Keeps only the best `limit` related records in a bounded min-heap: the
/// worst kept entry on top, replaced whenever a better record arrives.
struct RelatedBuilder {
    limit: usize,
    target: RelatedTarget,
    replace_rating: bool,
    next_order: usize,
    heap: BinaryHeap<Reverse<RelatedEntry>>,
}

impl RelatedBuilder {
    fn new(limit: usize, target: RelatedTarget, replace_rating: bool) -> Self {
        Self { limit, target, replace_rating, next_order: 0, heap: BinaryHeap::with_capacity(limit) }
    }

    /// Takes one visible record; the scan always continues to the end. The
    /// record is copied only when it enters the heap.
    fn take(&mut self, view: CatalogRecordRef<'_>) -> bool {
        let order = self.next_order;
        self.next_order += 1;
        if view.virtual_id() == self.target.virtual_id {
            return true;
        }
        let Some(shared) = self.target.shared_genres(view) else { return true };
        let rating_bits = listing_rating(view.properties(), self.replace_rating)
            .filter(|rating| *rating > 0.0)
            .map_or(0, f64::to_bits);
        let candidate = (shared, rating_bits, Reverse(order));
        let enters = self.heap.len() < self.limit || self.heap.peek().is_some_and(|worst| candidate > worst.0.key());
        if enters {
            if self.heap.len() >= self.limit {
                let _ = self.heap.pop();
            }
            self.heap.push(Reverse(RelatedEntry { shared, rating_bits, order, record: CatalogRecord::from(view) }));
        }
        true
    }

    /// The kept records, best first.
    fn records(self) -> Vec<CatalogRecord> {
        let mut entries: Vec<RelatedEntry> = self.heap.into_iter().map(|entry| entry.0).collect();
        entries.sort_unstable_by(|a, b| b.cmp(a));
        entries.into_iter().map(|entry| entry.record).collect()
    }
}

/// Reads the titles related to one title by its stored genres and its group, keeping only
/// the best `limit` records while scanning the target playlist once.
async fn scan_related(
    app_state: &AppState,
    api_user: &ApiUserContext,
    access: &CatalogAccess<'_>,
    target: RelatedTarget,
    replace_rating: bool,
) -> Result<Vec<CatalogRecord>, TuliproxError> {
    let mut builder = RelatedBuilder::new(RELATED_LIMIT, target, replace_rating);
    scan_catalog_records(app_state, api_user, access.cluster(), |view| {
        if !view.matches(access, None, None, true) {
            return true;
        }
        builder.take(view)
    })
    .await?;
    Ok(builder.records())
}

/// Sealed picture rewriting of one request, shared by poster, backdrop and still URLs.
/// Addresses stay relative and carry no user credentials; the resource route is public.
pub(super) struct CatalogPictures {
    encrypt_secret: [u8; 16],
    resource_url: String,
}

impl CatalogPictures {
    pub(super) fn new(app_state: &AppState) -> Self {
        let config = app_state.app_config.config.load();
        let web_ui_path = config.web_ui.as_ref().and_then(|web_ui| web_ui.path.as_deref()).unwrap_or("");
        Self {
            encrypt_secret: app_state.get_encrypt_secret(),
            resource_url: concat_path_leading_slash(web_ui_path, "api/v1/playlist/resource"),
        }
    }

    pub(super) fn seal(&self, raw: &str) -> Option<String> {
        if raw.is_empty() {
            return None;
        }
        let sealed = rewrite_epg_resource_icon(&self.encrypt_secret, &self.resource_url, Some(Arc::from(raw)))?;
        let text = sealed.to_string();
        (!text.is_empty()).then_some(text)
    }
}

fn poster_candidates(record: &CatalogRecord) -> Vec<&str> {
    let mut candidates: Vec<&str> = Vec::new();
    match record.properties() {
        Some(StreamProperties::Video(video)) => {
            if let Some(details) = &video.details {
                if let Some(cover_big) = &details.cover_big {
                    candidates.push(cover_big.as_ref());
                }
                if let Some(movie_image) = &details.movie_image {
                    candidates.push(movie_image.as_ref());
                }
            }
        }
        Some(StreamProperties::Series(series)) if !series.cover.is_empty() => {
            candidates.push(series.cover.as_ref());
        }
        _ => {}
    }
    let (logo, logo_small) = (record.logo(), record.logo_small());
    if !logo.is_empty() {
        candidates.push(logo);
    }
    if !logo_small.is_empty() {
        candidates.push(logo_small);
    }
    if let Some(StreamProperties::Video(video)) = record.properties() {
        if !video.stream_icon.is_empty() {
            candidates.push(video.stream_icon.as_ref());
        }
    }
    candidates
}

fn poster_url(record: &CatalogRecord, pictures: &CatalogPictures) -> Option<String> {
    poster_candidates(record).into_iter().find_map(|raw| pictures.seal(raw))
}

/// The listing rating, replaced by the stored effective rating when the config asks for it.
pub(super) fn listing_rating(properties: Option<&StreamProperties>, replace_rating: bool) -> Option<f64> {
    let properties = properties?;
    let replaced = replace_rating
        .then(|| properties.get_effective_rating())
        .flatten()
        .filter(|rating| rating.is_finite() && *rating > 0.0)
        .map(f64::from);
    let raw = match properties {
        StreamProperties::Video(video) => video.rating,
        StreamProperties::Series(series) => Some(series.rating),
        _ => None,
    };
    replaced.or(raw).filter(|rating| rating.is_finite() && *rating > 0.0)
}

pub(super) fn catalog_year(properties: Option<&StreamProperties>) -> Option<u32> {
    match properties? {
        StreamProperties::Video(video) => video.effective_year(),
        StreamProperties::Series(series) => series
            .details
            .as_ref()
            .and_then(|details| details.year)
            .filter(|year| *year > 0)
            .or_else(|| series.release_date.as_deref().and_then(extract_year)),
        properties => properties.get_release_year(),
    }
}

/// When a title was added, in unix seconds; for a series when it last changed.
fn catalog_added(properties: Option<&StreamProperties>) -> Option<String> {
    // The list of series only names the last change; the episodes are known after they were resolved.
    let changed = match properties? {
        StreamProperties::Series(series) => series.last_modified.as_deref().map(str::trim),
        _ => None,
    }
    .filter(|changed| changed.parse::<i64>().is_ok_and(|seconds| seconds > 0));
    changed.map(ToString::to_string).or_else(|| properties?.get_added().map(|added| added.to_string()))
}

pub(super) fn title_dto(record: &CatalogRecord, pictures: &CatalogPictures, replace_rating: bool) -> CatalogTitleDto {
    CatalogTitleDto {
        virtual_id: record.virtual_id(),
        title: record.title().to_string(),
        group: record.group().to_string(),
        poster: poster_url(record, pictures),
        rating: listing_rating(record.properties(), replace_rating),
        year: catalog_year(record.properties()),
        added: catalog_added(record.properties()),
    }
}

fn non_empty_arc(value: Option<&Arc<str>>) -> Option<String> {
    let text = value?;
    (!text.trim().is_empty()).then(|| text.to_string())
}

fn non_empty_text(value: &str) -> Option<String> { (!value.trim().is_empty()).then(|| value.to_string()) }

fn stored_extension(raw: &str) -> Option<String> {
    normalize_container_extension(raw).map(std::borrow::Cow::into_owned)
}

fn codec_from_value(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => map.get("codec_name").and_then(Value::as_str).and_then(non_empty_text),
        Value::Array(items) => items.first().and_then(codec_from_value),
        Value::String(text) => non_empty_text(text),
        _ => None,
    }
}

fn stored_codec(raw: Option<&Arc<str>>) -> Option<String> {
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(text) {
        Ok(value) => codec_from_value(&value),
        Err(_) => Some(text.to_string()),
    }
}

fn base_details(record: &CatalogRecord, replace_rating: bool) -> CatalogDetailsDto {
    let mut dto = CatalogDetailsDto {
        virtual_id: record.virtual_id(),
        title: record.title().to_string(),
        rating: listing_rating(record.properties(), replace_rating),
        year: catalog_year(record.properties()),
        ..CatalogDetailsDto::default()
    };
    match record.properties() {
        Some(StreamProperties::Video(video)) => {
            dto.container_extension = stored_extension(&video.container_extension);
            if let Some(details) = &video.details {
                dto.duration =
                    non_empty_arc(details.duration.as_ref()).or_else(|| non_empty_arc(details.runtime.as_ref()));
                dto.genre = non_empty_arc(details.genre.as_ref());
                dto.plot = non_empty_arc(details.plot.as_ref()).or_else(|| non_empty_arc(details.description.as_ref()));
                dto.director = non_empty_arc(details.director.as_ref());
                dto.cast = non_empty_arc(details.cast.as_ref()).or_else(|| non_empty_arc(details.actors.as_ref()));
                dto.video_codec = stored_codec(details.video.as_ref());
                dto.audio_codec = stored_codec(details.audio.as_ref());
            }
        }
        Some(StreamProperties::Series(series)) => {
            dto.duration = non_empty_arc(series.episode_run_time.as_ref());
            dto.genre = non_empty_arc(series.genre.as_ref());
            dto.plot = non_empty_arc(series.plot.as_ref());
            dto.director = non_empty_text(&series.director);
            dto.cast = non_empty_text(&series.cast);
            dto.container_extension = series
                .details
                .as_ref()
                .and_then(|details| details.episodes.as_ref())
                .and_then(|episodes| episodes.first())
                .and_then(|episode| stored_extension(&episode.container_extension));
        }
        _ => {}
    }
    dto
}

fn backdrop_urls(record: &CatalogRecord, pictures: &CatalogPictures) -> Vec<String> {
    let paths = match record.properties() {
        Some(StreamProperties::Video(video)) => {
            video.details.as_ref().and_then(|details| details.backdrop_path.as_deref())
        }
        Some(StreamProperties::Series(series)) => series.backdrop_path.as_deref(),
        _ => None,
    };
    paths.map_or_else(Vec::new, |paths| paths.iter().filter_map(|path| pictures.seal(path)).collect())
}

fn catalog_seasons(record: &CatalogRecord, pictures: &CatalogPictures) -> (bool, Vec<CatalogSeasonDto>) {
    let Some(StreamProperties::Series(series)) = record.properties() else { return (false, Vec::new()) };
    let Some(details) = series.details.as_ref() else { return (false, Vec::new()) };
    let Some(episodes) = details.episodes.as_ref() else { return (false, Vec::new()) };
    let mut seasons: Vec<CatalogSeasonDto> = Vec::new();
    for episode in episodes {
        let still = pictures.seal(&episode.movie_image);
        let dto = CatalogEpisodeDto {
            virtual_id: episode.id,
            season: episode.season,
            episode: episode.episode_num,
            title: episode.title.to_string(),
            plot: non_empty_arc(episode.plot.as_ref()),
            duration: non_empty_text(&episode.duration)
                .or_else(|| (episode.duration_secs > 0).then(|| episode.duration_secs.to_string())),
            still,
            container_extension: stored_extension(&episode.container_extension),
        };
        match seasons.iter_mut().find(|season| season.season == episode.season) {
            Some(season) => season.episodes.push(dto),
            None => seasons.push(CatalogSeasonDto { season: episode.season, episodes: vec![dto] }),
        }
    }
    (true, seasons)
}

async fn memory_record(
    app_state: &AppState,
    target: &ConfigTarget,
    virtual_id: u32,
    kind: CatalogKind,
) -> Option<CatalogRecord> {
    let playlists = app_state.playlists.data.read().await;
    let storage = playlists.get(target.name.as_str())?;
    let xtream_record = |storage: &TargetPlaylistStorage| -> Option<CatalogRecord> {
        let xtream_storage = storage.xtream.as_ref()?;
        let (tree, _) = xtream_storage.get_cluster(kind.cluster());
        tree.query(&virtual_id).map(|record| CatalogRecord::Xtream(record.clone()))
    };
    let m3u_record = |storage: &TargetPlaylistStorage| -> Option<CatalogRecord> {
        storage.m3u.as_ref()?.query(&virtual_id).map(|record| CatalogRecord::M3u(record.clone()))
    };
    if prefer_xtream_source(target) {
        xtream_record(storage).or_else(|| m3u_record(storage))
    } else {
        m3u_record(storage).or_else(|| xtream_record(storage))
    }
}

/// Loads one stored record of the caller target, with the memory trees as
/// fallback for records the shared lookup does not reach there.
async fn load_record(
    app_state: &AppState,
    api_user: &ApiUserContext,
    virtual_id: u32,
    kind: CatalogKind,
) -> Option<CatalogRecord> {
    match load_target_playlist_item(
        virtual_id,
        &app_state.app_config,
        &app_state.playlists,
        &api_user.target,
        Some(kind.cluster()),
    )
    .await
    {
        Some(LoadedTargetPlaylistItem::Xtream(record)) => Some(CatalogRecord::Xtream(record)),
        Some(LoadedTargetPlaylistItem::M3u(record)) => Some(CatalogRecord::M3u(record)),
        None => memory_record(app_state, &api_user.target, virtual_id, kind).await,
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct CatalogNewestQuery {
    pub limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
pub struct CatalogListQuery {
    pub group: Option<String>,
    pub search: Option<String>,
    #[serde(default)]
    pub field: CatalogSearchField,
    #[serde(default)]
    pub regex: bool,
    pub sort: Option<CatalogSort>,
    #[serde(default)]
    pub order: CatalogOrder,
    pub offset: Option<usize>,
    pub limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
pub struct CatalogDetailQuery {
    pub load: Option<bool>,
}

/// The validated list parameters: an exact group and a clamped page window. Only a blank group counts as missing.
fn validate_list_query(query: &CatalogListQuery) -> (Option<&str>, usize, usize) {
    let group = query.group.as_deref().filter(|group| !group.trim().is_empty());
    let offset = query.offset.unwrap_or(0);
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    (group, offset, limit)
}

pub(super) fn web_player_allowed(api_user: &ApiUserContext) -> bool { api_user.user.player_features.web_player }

async fn get_catalog_groups(app_state: &AppState, api_user: &ApiUserContext, kind: CatalogKind) -> Response {
    if !web_player_allowed(api_user) {
        return forbidden();
    }
    let access = CatalogAccess::new(app_state, api_user, kind).await;
    if !access.cluster_allowed() {
        return Json(Vec::<CatalogGroupDto>::new()).into_response();
    }
    match scan_groups(app_state, api_user, &access).await {
        Ok(groups) => Json(groups).into_response(),
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed_reading_catalog"),
    }
}

async fn get_catalog_newest(
    app_state: &AppState,
    api_user: &ApiUserContext,
    kind: CatalogKind,
    query: &CatalogNewestQuery,
) -> Response {
    if !web_player_allowed(api_user) {
        return forbidden();
    }
    let limit = query.limit.unwrap_or(NEWEST_DEFAULT_LIMIT).clamp(1, NEWEST_MAX_LIMIT);
    let access = CatalogAccess::new(app_state, api_user, kind).await;
    if !access.cluster_allowed() {
        return Json(Vec::<CatalogTitleDto>::new()).into_response();
    }
    match scan_newest(app_state, api_user, &access, limit).await {
        Ok(records) => {
            let pictures = CatalogPictures::new(app_state);
            let replace_rating = app_state.app_config.config.load().replace_xtream_rating();
            let items: Vec<CatalogTitleDto> =
                records.iter().map(|record| title_dto(record, &pictures, replace_rating)).collect();
            Json(items).into_response()
        }
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed_reading_catalog"),
    }
}

#[allow(clippy::result_large_err)]
async fn get_catalog_related(
    app_state: &AppState,
    api_user: &ApiUserContext,
    kind: CatalogKind,
    virtual_id: u32,
) -> Result<Response, Response> {
    let target = load_visible_record(app_state, api_user, virtual_id, kind).await?;
    let target = RelatedTarget {
        virtual_id,
        genres: target.view().genre().map_or_else(HashSet::new, parse_genres),
        group: target.group().to_string(),
    };
    let access = CatalogAccess::new(app_state, api_user, kind).await;
    let replace_rating = app_state.app_config.config.load().replace_xtream_rating();
    match scan_related(app_state, api_user, &access, target, replace_rating).await {
        Ok(records) => {
            let pictures = CatalogPictures::new(app_state);
            let items: Vec<CatalogTitleDto> =
                records.iter().map(|record| title_dto(record, &pictures, replace_rating)).collect();
            Ok(Json(items).into_response())
        }
        Err(_) => Err(error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed_reading_catalog")),
    }
}

async fn get_catalog_page(
    app_state: &AppState,
    api_user: &ApiUserContext,
    kind: CatalogKind,
    query: &CatalogListQuery,
) -> Response {
    if !web_player_allowed(api_user) {
        return forbidden();
    }
    let (group, offset, limit) = validate_list_query(query);
    let Ok(search) = CatalogSearch::new(query.search.as_deref(), query.field, query.regex) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_search");
    };
    let access = CatalogAccess::new(app_state, api_user, kind).await;
    if !access.cluster_allowed() {
        return Json(CatalogTitlePageDto { items: Vec::new(), next_offset: None }).into_response();
    }
    let replace_rating = app_state.app_config.config.load().replace_xtream_rating();
    let accepts = |view: CatalogRecordRef<'_>| {
        search.as_ref().is_none_or(|search| search.accepts(view, replace_rating))
            && view.matches(&access, group, None, false)
    };
    let page = if let Some(sort) = query.sort {
        let builder = SortedPageBuilder::new(sort, query.order, replace_rating, offset, limit);
        scan_sorted_page(app_state, api_user, &access, accepts, builder).await
    } else {
        scan_page(app_state, api_user, &access, accepts, PageBuilder::new(offset, limit)).await
    };
    let Ok((records, has_more)) = page else {
        return error_response(StatusCode::INTERNAL_SERVER_ERROR, "failed_reading_catalog");
    };
    let pictures = CatalogPictures::new(app_state);
    let items = records.iter().map(|record| title_dto(record, &pictures, replace_rating)).collect();
    let next_offset = has_more.then(|| offset.saturating_add(limit));
    Json(CatalogTitlePageDto { items, next_offset }).into_response()
}

#[allow(clippy::result_large_err)]
async fn load_visible_record(
    app_state: &AppState,
    api_user: &ApiUserContext,
    virtual_id: u32,
    kind: CatalogKind,
) -> Result<CatalogRecord, Response> {
    if !web_player_allowed(api_user) {
        return Err(forbidden());
    }
    if virtual_id == 0 {
        return Err(error_response(StatusCode::BAD_REQUEST, "invalid_virtual_id"));
    }
    let access = CatalogAccess::new(app_state, api_user, kind).await;
    if !access.cluster_allowed() {
        return Err(not_found());
    }
    let record = load_record(app_state, api_user, virtual_id, kind).await.ok_or_else(not_found)?;
    if !record.record_visible(&access) {
        return Err(not_found());
    }
    Ok(record)
}

fn movie_needs_load(record: &CatalogRecord) -> bool {
    !matches!(record.properties(), Some(StreamProperties::Video(video)) if video.details.is_some())
}

fn series_needs_load(record: &CatalogRecord) -> bool {
    !matches!(
        record.properties(),
        Some(StreamProperties::Series(series))
            if series.details.as_ref().is_some_and(|details| details.episodes.is_some())
    )
}

#[allow(clippy::result_large_err)]
async fn maybe_load_series_details(
    app_state: &AppState,
    api_user: &ApiUserContext,
    record: &CatalogRecord,
) -> Result<CatalogRecord, Response> {
    let target_name = api_user.target.name.as_str();
    let series_id = record.virtual_id();
    if !series_needs_load(record) {
        app_state.series_loads.clear_entry(target_name, series_id);
        return Ok(record.clone());
    }
    if matches!(record, CatalogRecord::M3u(_)) {
        // An M3U playlist holds no series episodes to fetch.
        return Ok(record.clone());
    }
    let current_epoch = app_state.playlists.item_index_epoch(target_name);
    if app_state.series_loads.is_failed(target_name, series_id, current_epoch) {
        return Ok(record.clone());
    }

    let guard = app_state.series_loads.guard_for(target_name, series_id).await;
    let _flight = guard.lock().await;

    let epoch_before = app_state.playlists.item_index_epoch(target_name);
    if app_state.series_loads.is_failed(target_name, series_id, epoch_before) {
        return Ok(record.clone());
    }

    let access = CatalogAccess::new(app_state, api_user, CatalogKind::Series).await;
    let current = match load_record(app_state, api_user, series_id, CatalogKind::Series).await {
        Some(loaded) if loaded.record_visible(&access) => loaded,
        Some(_) => return Err(not_found()),
        None => return Ok(record.clone()),
    };
    if !series_needs_load(&current) {
        app_state.series_loads.clear_entry(target_name, series_id);
        return Ok(current);
    }

    let mut pli = current.to_xtream_item();
    // Series details without episodes must not answer from the resolved-info cache.
    pli.clear_series_details();
    let _ =
        load_stream_info_from_provider(app_state, &api_user.user, &api_user.target, &pli, XtreamCluster::Series, "")
            .await;

    let access = CatalogAccess::new(app_state, api_user, CatalogKind::Series).await;
    match load_record(app_state, api_user, series_id, CatalogKind::Series).await {
        Some(loaded) if loaded.record_visible(&access) => {
            if series_needs_load(&loaded) {
                if app_state.playlists.item_index_epoch(target_name) == epoch_before {
                    app_state.series_loads.record_failure(target_name, series_id, epoch_before);
                }
            } else {
                app_state.series_loads.clear_entry(target_name, series_id);
            }
            Ok(loaded)
        }
        Some(_) => Err(not_found()),
        None => {
            if app_state.playlists.item_index_epoch(target_name) == epoch_before {
                app_state.series_loads.record_failure(target_name, series_id, epoch_before);
            }
            Ok(current)
        }
    }
}

/// Loads missing details from the provider when asked, through the shared Xtream
/// stream-info path, and answers the reloaded stored record. Visibility is checked
/// again on that record; a load failure keeps the stored record.
#[allow(clippy::result_large_err)]
async fn maybe_load_details(
    app_state: &AppState,
    api_user: &ApiUserContext,
    record: &CatalogRecord,
    kind: CatalogKind,
    load: bool,
    is_head: bool,
) -> Result<CatalogRecord, Response> {
    if !load || is_head {
        return Ok(record.clone());
    }
    if kind == CatalogKind::Series {
        return maybe_load_series_details(app_state, api_user, record).await;
    }
    if !movie_needs_load(record) {
        return Ok(record.clone());
    }
    let pli = record.to_xtream_item();
    if matches!(record, CatalogRecord::M3u(_)) {
        load_m3u_vod_info_from_provider(app_state, &api_user.target, &pli).await;
    } else {
        let _ =
            load_stream_info_from_provider(app_state, &api_user.user, &api_user.target, &pli, kind.cluster(), "").await;
    }
    let access = CatalogAccess::new(app_state, api_user, kind).await;
    match load_record(app_state, api_user, record.virtual_id(), kind).await {
        Some(loaded) if loaded.record_visible(&access) => Ok(loaded),
        Some(_) => Err(not_found()),
        None => Ok(record.clone()),
    }
}

#[allow(clippy::result_large_err)]
async fn get_movie_details(
    app_state: &AppState,
    api_user: &ApiUserContext,
    virtual_id: u32,
    load: bool,
    is_head: bool,
) -> Result<CatalogDetailsDto, Response> {
    let record = load_visible_record(app_state, api_user, virtual_id, CatalogKind::Movies).await?;
    let record = maybe_load_details(app_state, api_user, &record, CatalogKind::Movies, load, is_head).await?;
    let pictures = CatalogPictures::new(app_state);
    let mut dto = base_details(&record, app_state.app_config.config.load().replace_xtream_rating());
    dto.poster = poster_url(&record, &pictures);
    dto.backdrops = backdrop_urls(&record, &pictures);
    Ok(dto)
}

#[allow(clippy::result_large_err)]
async fn get_series_details(
    app_state: &AppState,
    api_user: &ApiUserContext,
    virtual_id: u32,
    load: bool,
    is_head: bool,
) -> Result<CatalogSeriesDetailsDto, Response> {
    let record = load_visible_record(app_state, api_user, virtual_id, CatalogKind::Series).await?;
    let record = maybe_load_details(app_state, api_user, &record, CatalogKind::Series, load, is_head).await?;
    let pictures = CatalogPictures::new(app_state);
    let mut dto = base_details(&record, app_state.app_config.config.load().replace_xtream_rating());
    dto.poster = poster_url(&record, &pictures);
    dto.backdrops = backdrop_urls(&record, &pictures);
    let (episodes_loaded, seasons) = catalog_seasons(&record, &pictures);
    Ok(CatalogSeriesDetailsDto { details: dto, episodes_loaded, seasons })
}

pub async fn get_movie_groups(State(app_state): State<Arc<AppState>>, api_user: ApiUserContext) -> Response {
    get_catalog_groups(&app_state, &api_user, CatalogKind::Movies).await
}

pub async fn get_series_groups(State(app_state): State<Arc<AppState>>, api_user: ApiUserContext) -> Response {
    get_catalog_groups(&app_state, &api_user, CatalogKind::Series).await
}

pub async fn get_movies_newest(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Query(query): Query<CatalogNewestQuery>,
) -> Response {
    get_catalog_newest(&app_state, &api_user, CatalogKind::Movies, &query).await
}

pub async fn get_series_newest(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Query(query): Query<CatalogNewestQuery>,
) -> Response {
    get_catalog_newest(&app_state, &api_user, CatalogKind::Series, &query).await
}

pub async fn get_movie_related(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(virtual_id): Path<u32>,
) -> Response {
    get_catalog_related(&app_state, &api_user, CatalogKind::Movies, virtual_id).await.unwrap_or_else(|refused| refused)
}

pub async fn get_series_related(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(virtual_id): Path<u32>,
) -> Response {
    get_catalog_related(&app_state, &api_user, CatalogKind::Series, virtual_id).await.unwrap_or_else(|refused| refused)
}

pub async fn get_movies(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Query(query): Query<CatalogListQuery>,
) -> Response {
    get_catalog_page(&app_state, &api_user, CatalogKind::Movies, &query).await
}

pub async fn get_series(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Query(query): Query<CatalogListQuery>,
) -> Response {
    get_catalog_page(&app_state, &api_user, CatalogKind::Series, &query).await
}

pub async fn get_movie(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(virtual_id): Path<u32>,
    Query(query): Query<CatalogDetailQuery>,
    method: Method,
) -> Response {
    match get_movie_details(&app_state, &api_user, virtual_id, query.load.unwrap_or(false), method == Method::HEAD)
        .await
    {
        Ok(dto) => Json(dto).into_response(),
        Err(response) => response,
    }
}

pub async fn get_series_details_route(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path(virtual_id): Path<u32>,
    Query(query): Query<CatalogDetailQuery>,
    method: Method,
) -> Response {
    match get_series_details(&app_state, &api_user, virtual_id, query.load.unwrap_or(false), method == Method::HEAD)
        .await
    {
        Ok(dto) => Json(dto).into_response(),
        Err(response) => response,
    }
}

/// Registers the catalog routes under `/catalog` of the `/me` player API.
pub fn me_catalog_api_router() -> Router<Arc<AppState>> {
    Router::new().nest(
        "/catalog",
        Router::new()
            .route("/movies/groups", get(get_movie_groups))
            .route("/series/groups", get(get_series_groups))
            .route("/movies", get(get_movies))
            .route("/series", get(get_series))
            .route("/movies/newest", get(get_movies_newest))
            .route("/series/newest", get(get_series_newest))
            .route("/movies/{virtual_id}", get(get_movie))
            .route("/series/{virtual_id}", get(get_series_details_route))
            .route("/movies/{virtual_id}/related", get(get_movie_related))
            .route("/series/{virtual_id}/related", get(get_series_related)),
    )
}

#[cfg(test)]
#[allow(clippy::too_many_lines)]
mod tests {
    use super::*;
    use crate::{
        api::model::create_test_app_state,
        auth::create_jwt_api_user,
        model::{ApiProxyConfig, Config, ConfigInput, ConfigSource, ConfigTarget, SourcesConfig},
    };
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
    };
    use shared::model::{
        ApiProxyConfigDto, ApiProxyServerInfoDto, CatalogDetailsDto, CatalogGroupDto, CatalogSeriesDetailsDto,
        CatalogTitlePageDto, ClusterFlags, M3uTargetOutputDto, PlayerFeaturesDto, ProxyUserCredentialsDto,
        SeriesStreamDetailEpisodeProperties, SeriesStreamDetailProperties, SeriesStreamProperties, TargetUserDto,
        UserId, VideoStreamDetailProperties, VideoStreamProperties, VirtualId, WebAuthConfigDto, WebUiConfigDto,
        XtreamTargetOutputDto,
    };
    use std::net::SocketAddr;
    use tempfile::TempDir;
    use tower::ServiceExt;
    use tuliprox_core::model::{M3uTargetOutput, TargetOutput, XtreamTargetOutput};
    use tuliprox_repository::{
        bplustree::BPlusTree, get_target_storage_path, m3u_get_file_path_for_db, xtream_get_file_path,
        xtream_get_storage_path, PlaylistXtreamStorage, TargetPlaylistStorage, VirtualIdRecord,
    };

    struct CatalogTestEnv {
        dir: TempDir,
        app_state: Arc<AppState>,
        alice_token: String,
        bob_token: String,
        carol_token: String,
        dave_token: String,
        eve_token: String,
    }

    fn catalog_target(id: u16, name: &str, xtream: bool) -> Arc<ConfigTarget> {
        let mut output = Vec::new();
        if xtream {
            output.push(TargetOutput::Xtream(XtreamTargetOutput::from(&XtreamTargetOutputDto::default())));
        }
        output.push(TargetOutput::M3u(M3uTargetOutput::from(&M3uTargetOutputDto::default())));
        Arc::new(ConfigTarget {
            managed_channels: Vec::new(),
            curation: None,
            id,
            enabled: true,
            name: name.into(),
            options: None,
            sort: None,
            filter: tuliprox_core::model::StagedFilter::default(),
            output,
            rename: None,
            mapping_ids: None,
            mapping: Arc::default(),
            favourites: None,
            processing_order: shared::model::ProcessingOrder::default(),
            execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
        })
    }

    fn credentials(username: &str, web_player: bool) -> ProxyUserCredentialsDto {
        ProxyUserCredentialsDto {
            username: username.into(),
            password: "pass".into(),
            ui_enabled: true,
            max_connections: 5,
            player_features: Some(PlayerFeaturesDto { web_player: Some(web_player), ..Default::default() }),
            ..Default::default()
        }
    }

    fn setup_catalog_env() -> CatalogTestEnv {
        let dir = TempDir::new().unwrap();
        let web_auth_dto = WebAuthConfigDto {
            enabled: true,
            issuer: "test".into(),
            secret: "test-secret".into(),
            ..Default::default()
        };
        let web_ui_dto = WebUiConfigDto {
            enabled: true,
            auth: Some(web_auth_dto.clone()),
            user_ui_enabled: true,
            ..Default::default()
        };
        let config = Config {
            storage_dir: dir.path().to_string_lossy().to_string(),
            web_ui: Some((&web_ui_dto).into()),
            ..Default::default()
        };
        let app_state = create_test_app_state(config);
        let main_target = catalog_target(1, "main", true);
        let m3u_target = catalog_target(2, "m3uonly", false);
        let provider = ConfigInput { id: 1, name: "provider".into(), enabled: true, ..Default::default() };
        let sources = SourcesConfig {
            inputs: vec![Arc::new(provider)],
            sources: vec![
                ConfigSource { inputs: vec!["provider".into()], targets: vec![Arc::clone(&main_target)] },
                ConfigSource { inputs: vec!["provider".into()], targets: vec![m3u_target] },
            ],
            ..Default::default()
        };
        app_state.app_config.sources.store(Arc::new(sources));

        let mut alice = credentials("alice", true);
        alice.filter = Some("Group = \"Movies\"".into());
        let mut dave = credentials("dave", true);
        dave.output_clusters = Some(ClusterFlags::Vod);
        let api_proxy_dto = ApiProxyConfigDto {
            server: vec![ApiProxyServerInfoDto {
                name: "default".into(),
                protocol: "http".into(),
                host: "localhost".into(),
                port: Some("8080".into()),
                timezone: "UTC".into(),
                message: String::new(),
                path: None,
            }],
            user: vec![
                TargetUserDto {
                    target: "main".into(),
                    credentials: vec![alice, credentials("bob", true), credentials("carol", false), dave],
                },
                TargetUserDto { target: "m3uonly".into(), credentials: vec![credentials("eve", true)] },
            ],
            ..Default::default()
        };
        let mut api_proxy = ApiProxyConfig::from(&api_proxy_dto);
        for tu in &mut api_proxy.user {
            for cred in &mut tu.credentials {
                Arc::make_mut(cred).resolve_plan(&std::collections::HashMap::new());
            }
        }
        app_state.app_config.set_api_proxy(api_proxy).unwrap();

        let web_auth = app_state.app_config.config.load().web_ui.as_ref().unwrap().auth.as_ref().unwrap().clone();
        let token = |name: &str| create_jwt_api_user(&web_auth, name, UserId::api(name)).unwrap();
        CatalogTestEnv {
            dir,
            app_state,
            alice_token: token("alice"),
            bob_token: token("bob"),
            carol_token: token("carol"),
            dave_token: token("dave"),
            eve_token: token("eve"),
        }
    }

    fn mock_peer() -> axum::extract::connect_info::MockConnectInfo<SocketAddr> {
        axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345)))
    }

    fn catalog_router(env: &CatalogTestEnv) -> axum::Router<()> {
        crate::api::endpoints::me_player_api::me_player_api_register("")
            .layer(mock_peer())
            .with_state(Arc::clone(&env.app_state))
    }

    async fn request(router: &axum::Router<()>, method: &str, uri: &str, token: &str) -> (StatusCode, Vec<u8>) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let res = router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = to_bytes(res.into_body(), 262_144).await.unwrap().to_vec();
        (status, bytes)
    }

    fn poster_url(vid: u32) -> String { format!("http://192.168.1.20/poster{vid}.jpg") }

    fn video_props(vid: u32, title: &str) -> VideoStreamProperties {
        VideoStreamProperties {
            name: Arc::from(title),
            stream_id: vid,
            stream_icon: Arc::from(poster_url(vid).as_str()),
            added: Arc::from("1700000000"),
            container_extension: Arc::from("mkv"),
            rating: Some(8.5),
            year: Some(2024),
            details: Some(VideoStreamDetailProperties {
                genre: Some(Arc::from("Drama")),
                plot: Some(Arc::from("A plot")),
                director: Some(Arc::from("A Director")),
                cast: Some(Arc::from("Actor One")),
                duration: Some(Arc::from("01:30:00")),
                backdrop_path: Some(vec![
                    Arc::from("http://192.168.1.20/back1.jpg"),
                    Arc::from("http://192.168.1.20/back2.jpg"),
                ]),
                video: Some(Arc::from("{\"codec_name\":\"h264\",\"profile\":\"High\"}")),
                audio: Some(Arc::from("{\"codec_name\":\"aac\"}")),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn movie_item(vid: u32, group: &str, title: &str, ordinal: u32) -> XtreamPlaylistItem {
        XtreamPlaylistItem {
            virtual_id: VirtualId::new(vid),
            provider_id: vid,
            name: Arc::from(title),
            logo: Arc::from(poster_url(vid).as_str()),
            logo_small: Arc::from(""),
            group: Arc::from(group),
            title: Arc::from(title),
            parent_code: Arc::from(""),
            rec: Arc::from(""),
            url: Arc::from(format!("https://provider.example/movie/{vid}.mkv")),
            epg_channel_id: None,
            xtream_cluster: XtreamCluster::Video,
            additional_properties: Some(StreamProperties::Video(Box::new(video_props(vid, title)))),
            item_type: PlaylistItemType::Video,
            category_id: 10,
            input_name: Arc::from("provider"),
            channel_no: 0,
            source_ordinal: ordinal,
            input_stream_id: Arc::from(vid.to_string()),
            upstream_user_agent: None,
            input_url: Arc::from(""),
        }
    }

    fn episode_item(id: u32, season: u32, episode: u32, title: &str) -> SeriesStreamDetailEpisodeProperties {
        SeriesStreamDetailEpisodeProperties {
            id,
            episode_num: episode,
            season,
            title: Arc::from(title),
            container_extension: Arc::from("mkv"),
            plot: Some(Arc::from("Episode plot")),
            duration_secs: 2700,
            duration: Arc::from("00:45:00"),
            movie_image: Arc::from(format!("http://192.168.1.20/ep{id}.jpg")),
            ..Default::default()
        }
    }

    fn series_props(
        vid: u32,
        title: &str,
        episodes: Option<Vec<SeriesStreamDetailEpisodeProperties>>,
    ) -> SeriesStreamProperties {
        SeriesStreamProperties {
            name: Arc::from(title),
            series_id: vid,
            cover: Arc::from(poster_url(vid).as_str()),
            cast: Arc::from("Cast A"),
            director: Arc::from("Director B"),
            episode_run_time: Some(Arc::from("45 min")),
            genre: Some(Arc::from("Sci-Fi")),
            plot: Some(Arc::from("Series plot")),
            rating: 9.0,
            release_date: Some(Arc::from("2023-01-01")),
            backdrop_path: Some(vec![Arc::from("http://192.168.1.20/seriesback.jpg")]),
            details: episodes.map(|episodes| SeriesStreamDetailProperties {
                year: Some(2023),
                seasons: None,
                episodes: Some(episodes),
            }),
            ..Default::default()
        }
    }

    fn series_item(
        vid: u32,
        group: &str,
        title: &str,
        ordinal: u32,
        episodes: Option<Vec<SeriesStreamDetailEpisodeProperties>>,
    ) -> XtreamPlaylistItem {
        XtreamPlaylistItem {
            virtual_id: VirtualId::new(vid),
            provider_id: vid,
            name: Arc::from(title),
            logo: Arc::from(poster_url(vid).as_str()),
            logo_small: Arc::from(""),
            group: Arc::from(group),
            title: Arc::from(title),
            parent_code: Arc::from(""),
            rec: Arc::from(""),
            url: Arc::from(format!("https://provider.example/series/{vid}")),
            epg_channel_id: None,
            xtream_cluster: XtreamCluster::Series,
            additional_properties: Some(StreamProperties::Series(Box::new(series_props(vid, title, episodes)))),
            item_type: PlaylistItemType::SeriesInfo,
            category_id: 20,
            input_name: Arc::from("provider"),
            channel_no: 0,
            source_ordinal: ordinal,
            input_stream_id: Arc::from(vid.to_string()),
            upstream_user_agent: None,
            input_url: Arc::from(""),
        }
    }

    fn m3u_item(
        vid: u32,
        group: &str,
        title: &str,
        ordinal: u32,
        item_type: PlaylistItemType,
        properties: StreamProperties,
    ) -> M3uPlaylistItem {
        M3uPlaylistItem {
            virtual_id: VirtualId::new(vid),
            provider_id: Arc::from(vid.to_string()),
            name: Arc::from(title),
            chno: 0,
            logo: Arc::from(poster_url(vid).as_str()),
            logo_small: Arc::from(""),
            group: Arc::from(group),
            title: Arc::from(title),
            parent_code: Arc::from(""),
            audio_track: Arc::from(""),
            time_shift: Arc::from(""),
            rec: Arc::from(""),
            url: Arc::from(format!("https://provider.example/item/{vid}.mkv")),
            epg_channel_id: None,
            input_name: Arc::from("provider"),
            item_type,
            t_stream_url: Arc::from(""),
            t_resource_url: None,
            t_catchup_source: None,
            t_catchup_mode: None,
            source_ordinal: ordinal,
            additional_properties: Some(properties),
            input_stream_id: Arc::from(vid.to_string()),
            upstream_user_agent: None,
            input_url: Arc::from(""),
        }
    }

    fn seed_movies(env: &CatalogTestEnv) {
        seed_xtream_disk(
            env,
            XtreamCluster::Video,
            vec![
                movie_item(201, "Movies", "Alpha Movie", 2),
                movie_item(202, "Movies", "beta Movie", 1),
                movie_item(203, "Docs", "Gamma Doc", 4),
                movie_item(204, "Movies", "Delta Movie", 3),
            ],
        );
    }

    fn seed_xtream_disk(env: &CatalogTestEnv, cluster: XtreamCluster, items: Vec<XtreamPlaylistItem>) {
        let config = env.app_state.app_config.config.load();
        let storage = xtream_get_storage_path(&config, "main").unwrap();
        let path = xtream_get_file_path(&storage, cluster);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut tree = BPlusTree::new();
        for item in items {
            tree.insert(item.virtual_id.get(), item);
        }
        tree.store_with_index(&path, |item: &XtreamPlaylistItem| item.source_ordinal).unwrap();
    }

    fn seed_m3u_disk(env: &CatalogTestEnv, target_name: &str, items: Vec<M3uPlaylistItem>) {
        let config = env.app_state.app_config.config.load();
        let target_path = get_target_storage_path(&config, target_name).unwrap();
        let path = m3u_get_file_path_for_db(&target_path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let mut tree = BPlusTree::new();
        for item in items {
            tree.insert(item.virtual_id.get(), item);
        }
        tree.store_with_index(&path, |item: &M3uPlaylistItem| item.source_ordinal).unwrap();
    }

    fn page_ids(page: &CatalogTitlePageDto) -> Vec<u32> { page.items.iter().map(|item| item.virtual_id).collect() }

    /// Opens a sealed catalog picture of `env` and checks it hides user credentials and the origin.
    fn opened_picture(env: &CatalogTestEnv, picture: &str) -> String {
        assert!(picture.starts_with("/api/v1/playlist/resource/"), "picture must be relative sealed: {picture}");
        assert!(!picture.contains("bob"), "picture must not carry a user name: {picture}");
        assert!(!picture.contains("/pass/"), "picture must not carry a password: {picture}");
        assert!(!picture.contains("192.168.1.20"), "picture must not carry the provider host: {picture}");
        let token = picture.strip_prefix("/api/v1/playlist/resource/").unwrap();
        shared::utils::open_web_ui_resource_url(&env.app_state.get_encrypt_secret(), token).unwrap()
    }

    fn provider_vod_info() -> Value {
        json!({
            "info": {
                "name": "Alpha Movie", "genre": "Drama", "plot": "Provider plot",
                "director": "Provider Director", "cast": "Provider Cast",
                "duration": "01:30:00", "year": 2024,
                "video": { "codec_name": "hevc" }, "audio": { "codec_name": "aac" }
            },
            "movie_data": { "stream_id": 501, "name": "Alpha Movie", "container_extension": "mkv", "category_id": 10 }
        })
    }

    fn provider_series_info() -> Value {
        json!({
            "info": {
                "name": "Space Journey", "genre": "Sci-Fi", "plot": "Provider series plot",
                "cast": "Provider Cast", "director": "Provider Director",
                "cover": "http://192.168.1.20/seriescover.jpg", "release_date": "2023-01-01",
                "rating": "9.0", "episode_run_time": "45 min"
            },
            "seasons": [{ "season_number": 1, "episode_count": 2, "name": "Season 1" }],
            "episodes": {
                "1": [
                    {
                        "id": 5551, "episode_num": 1, "season": 1, "title": "Pilot",
                        "container_extension": "mkv",
                        "info": {
                            "movie_image": "http://192.168.1.20/ep5551.jpg", "plot": "Episode plot",
                            "duration_secs": 2700, "duration": "00:45:00"
                        }
                    },
                    {
                        "id": 5552, "episode_num": 2, "season": 1, "title": "Second",
                        "container_extension": "mkv",
                        "info": {
                            "movie_image": "http://192.168.1.20/ep5552.jpg", "plot": "Episode plot",
                            "duration_secs": 2700, "duration": "00:45:00"
                        }
                    }
                ]
            }
        })
    }

    /// Counting mock Xtream provider on loopback, answering the info actions.
    struct CatalogProvider {
        url: String,
        actions: Arc<std::sync::Mutex<Vec<String>>>,
        fail: Arc<std::sync::atomic::AtomicBool>,
        deselect_file: Arc<std::sync::Mutex<Option<std::path::PathBuf>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl CatalogProvider {
        async fn start() -> Self {
            let actions = Arc::new(std::sync::Mutex::new(Vec::new()));
            let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let deselect_file: Arc<std::sync::Mutex<Option<std::path::PathBuf>>> =
                Arc::new(std::sync::Mutex::new(None));
            let seen = Arc::clone(&actions);
            let failing = Arc::clone(&fail);
            let deselecting = Arc::clone(&deselect_file);
            let router =
                axum::Router::new().fallback(
                    move |uri: axum::http::Uri,
                          axum::extract::Query(query): axum::extract::Query<
                        std::collections::HashMap<String, String>,
                    >| {
                        let action = query.get("action").cloned().unwrap_or_else(|| uri.path().to_string());
                        seen.lock().unwrap().push(action.clone());
                        if let Some(path) = deselecting.lock().unwrap().take() {
                            if let Some(parent) = path.parent() {
                                let _ = std::fs::create_dir_all(parent);
                            }
                            let _ = std::fs::write(&path, br#"{"vod":["Movies"]}"#);
                        }
                        let response: axum::response::Response = if uri.path() == "/poster201.jpg" {
                            (axum::http::StatusCode::OK, "poster-bytes").into_response()
                        } else if failing.load(std::sync::atomic::Ordering::SeqCst) {
                            axum::Json(json!({})).into_response()
                        } else if action == "get_vod_info" {
                            axum::Json(provider_vod_info()).into_response()
                        } else if action == "get_series_info" {
                            axum::Json(provider_series_info()).into_response()
                        } else {
                            axum::Json(json!({})).into_response()
                        };
                        std::future::ready(response)
                    },
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            Self { url, actions, fail, deselect_file, task }
        }

        fn take_actions(&self) -> Vec<String> { std::mem::take(&mut *self.actions.lock().unwrap()) }

        fn arm_deselect(&self, path: std::path::PathBuf) { *self.deselect_file.lock().unwrap() = Some(path); }
    }

    impl Drop for CatalogProvider {
        fn drop(&mut self) { self.task.abort(); }
    }

    fn wire_provider(env: &CatalogTestEnv, url: &str) {
        let input = Arc::new(crate::model::ConfigInput {
            id: 1,
            name: "provider".into(),
            input_type: shared::model::InputType::Xtream,
            enabled: true,
            url: url.into(),
            username: Some("fixture".into()),
            password: Some("pass".into()),
            ..Default::default()
        });
        let sources = env.app_state.app_config.sources.load();
        let find_target = |name: &str| {
            sources
                .sources
                .iter()
                .flat_map(|source| source.targets.iter())
                .find(|target| target.name == name)
                .map(Arc::clone)
                .unwrap()
                .clone()
        };
        let main_target = find_target("main");
        let m3u_target = find_target("m3uonly");
        env.app_state.app_config.sources.store(Arc::new(SourcesConfig {
            inputs: vec![Arc::clone(&input)],
            sources: vec![
                ConfigSource { inputs: vec![Arc::clone(&input.name)], targets: vec![main_target] },
                ConfigSource { inputs: Vec::new(), targets: vec![m3u_target] },
            ],
            ..Default::default()
        }));
        env.app_state.active_provider.update_config(&env.app_state.app_config);
    }

    fn bare_movie(vid: u32) -> XtreamPlaylistItem {
        let mut item = movie_item(vid, "Movies", "Alpha Movie", 1);
        if let Some(StreamProperties::Video(video)) = &mut item.additional_properties {
            video.details = None;
        }
        item
    }

    fn bare_series(vid: u32) -> XtreamPlaylistItem { series_item(vid, "Series", "Space Journey", 1, None) }

    #[tokio::test]
    async fn movies_groups_list_order_search_and_paging() {
        let env = setup_catalog_env();
        seed_movies(&env);
        let router = catalog_router(&env);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/groups", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let groups: Vec<CatalogGroupDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            groups,
            vec![
                CatalogGroupDto { group: "Movies".into(), count: 3 },
                CatalogGroupDto { group: "Docs".into(), count: 1 },
            ]
        );

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies?limit=2", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let page: CatalogTitlePageDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page_ids(&page), vec![202, 201]);
        assert_eq!(page.next_offset, Some(2));
        let first = &page.items[0];
        assert_eq!(first.title, "beta Movie");
        assert_eq!(first.group, "Movies");
        assert_eq!(first.rating, Some(8.5));
        assert_eq!(first.year, Some(2024));
        assert_eq!(first.added.as_deref(), Some("1700000000"));
        assert_eq!(opened_picture(&env, first.poster.as_deref().unwrap()), poster_url(202));

        let (status, bytes) =
            request(&router, "GET", "/api/v1/me/catalog/movies?limit=2&offset=2", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let page: CatalogTitlePageDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page_ids(&page), vec![204, 203]);
        assert_eq!(page.next_offset, None);

        // Paging in steps of three walks the whole list without gaps or doubles.
        let mut seen: Vec<u32> = Vec::new();
        let mut offset = 0_usize;
        loop {
            let uri = format!("/api/v1/me/catalog/movies?limit=3&offset={offset}");
            let (status, bytes) = request(&router, "GET", &uri, &env.bob_token).await;
            assert_eq!(status, StatusCode::OK);
            let page: CatalogTitlePageDto = serde_json::from_slice(&bytes).unwrap();
            seen.extend(page_ids(&page));
            match page.next_offset {
                Some(next) => offset = next,
                None => break,
            }
        }
        assert_eq!(seen, vec![202, 201, 204, 203]);

        for (uri, expected) in [
            ("/api/v1/me/catalog/movies?search=ALPHA", vec![201]),
            ("/api/v1/me/catalog/movies?group=Docs", vec![203]),
            ("/api/v1/me/catalog/movies?group=Movies&search=delta", vec![204]),
            ("/api/v1/me/catalog/movies?group=Docs&search=delta", Vec::new()),
        ] {
            let (status, bytes) = request(&router, "GET", uri, &env.bob_token).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            let page: CatalogTitlePageDto = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(page_ids(&page), expected, "{uri}");
            assert_eq!(page.next_offset, None, "{uri}");
        }
    }

    #[tokio::test]
    async fn catalog_content_filter_clusters_and_web_player_right() {
        let env = setup_catalog_env();
        seed_movies(&env);
        seed_xtream_disk(
            &env,
            XtreamCluster::Series,
            vec![series_item(301, "Series", "Space Journey", 1, Some(vec![episode_item(901, 1, 1, "Pilot")]))],
        );
        let router = catalog_router(&env);

        // Alice may only see the Movies group: counts, lists, search and details hide Docs.
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/groups", &env.alice_token).await;
        assert_eq!(status, StatusCode::OK);
        let groups: Vec<CatalogGroupDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(groups, vec![CatalogGroupDto { group: "Movies".into(), count: 3 }]);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies", &env.alice_token).await;
        assert_eq!(status, StatusCode::OK);
        let page: CatalogTitlePageDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page_ids(&page), vec![202, 201, 204]);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies?search=gamma", &env.alice_token).await;
        assert_eq!(status, StatusCode::OK);
        let page: CatalogTitlePageDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page_ids(&page), Vec::<u32>::new());

        let (hidden_status, hidden_body) =
            request(&router, "GET", "/api/v1/me/catalog/movies/203", &env.alice_token).await;
        let (missing_status, missing_body) =
            request(&router, "GET", "/api/v1/me/catalog/movies/9999", &env.bob_token).await;
        assert_eq!(hidden_status, StatusCode::NOT_FOUND);
        assert_eq!(missing_status, StatusCode::NOT_FOUND);
        assert_eq!(hidden_body, missing_body);

        // Dave has the movie cluster only: series answers empty or not found, never counts.
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/series/groups", &env.dave_token).await;
        assert_eq!(status, StatusCode::OK);
        let groups: Vec<CatalogGroupDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(groups, Vec::<CatalogGroupDto>::new());
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/series", &env.dave_token).await;
        assert_eq!(status, StatusCode::OK);
        let page: CatalogTitlePageDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page, CatalogTitlePageDto { items: Vec::new(), next_offset: None });
        let (status, _) = request(&router, "GET", "/api/v1/me/catalog/series/301", &env.dave_token).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Carol has no web player right: every catalog route answers 403 with a JSON error.
        for uri in [
            "/api/v1/me/catalog/movies/groups",
            "/api/v1/me/catalog/series/groups",
            "/api/v1/me/catalog/movies",
            "/api/v1/me/catalog/series",
            "/api/v1/me/catalog/movies/201",
            "/api/v1/me/catalog/series/301",
        ] {
            let (status, bytes) = request(&router, "GET", uri, &env.carol_token).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body, json!({ "error": "forbidden" }), "{uri}");
        }
    }

    #[tokio::test]
    async fn movie_and_series_details_from_stored_data() {
        let env = setup_catalog_env();
        let mut bare = movie_item(205, "Movies", "Bare Movie", 5);
        bare.additional_properties = None;
        seed_xtream_disk(&env, XtreamCluster::Video, vec![movie_item(201, "Movies", "Alpha Movie", 2), bare]);
        seed_xtream_disk(
            &env,
            XtreamCluster::Series,
            vec![
                series_item(
                    301,
                    "Series",
                    "Space Journey",
                    1,
                    Some(vec![
                        episode_item(901, 1, 1, "Pilot"),
                        episode_item(902, 1, 2, "Second"),
                        episode_item(903, 2, 1, "Return"),
                    ]),
                ),
                series_item(302, "Series", "Unloaded Show", 2, None),
            ],
        );
        let router = catalog_router(&env);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/201", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let dto: CatalogDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(dto.virtual_id, 201);
        assert_eq!(dto.title, "Alpha Movie");
        assert_eq!(dto.year, Some(2024));
        assert_eq!(dto.duration.as_deref(), Some("01:30:00"));
        assert_eq!(dto.genre.as_deref(), Some("Drama"));
        assert_eq!(dto.rating, Some(8.5));
        assert_eq!(dto.plot.as_deref(), Some("A plot"));
        assert_eq!(dto.director.as_deref(), Some("A Director"));
        assert_eq!(dto.cast.as_deref(), Some("Actor One"));
        assert_eq!(dto.container_extension.as_deref(), Some("mkv"));
        assert_eq!(dto.video_codec.as_deref(), Some("h264"));
        assert_eq!(dto.audio_codec.as_deref(), Some("aac"));
        assert_eq!(opened_picture(&env, dto.poster.as_deref().unwrap()), poster_url(201));
        assert_eq!(dto.backdrops.len(), 2);
        assert_eq!(opened_picture(&env, &dto.backdrops[0]), "http://192.168.1.20/back1.jpg");
        assert_eq!(opened_picture(&env, &dto.backdrops[1]), "http://192.168.1.20/back2.jpg");

        // A movie without stored details answers its stored basics only, with no provider request.
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/205", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body.get("title").and_then(Value::as_str), Some("Bare Movie"));
        assert!(body.get("poster").and_then(Value::as_str).is_some_and(|poster| !poster.is_empty()));
        for field in [
            "year",
            "duration",
            "genre",
            "rating",
            "plot",
            "director",
            "cast",
            "container_extension",
            "video_codec",
            "audio_codec",
            "backdrops",
        ] {
            assert!(body.get(field).is_none(), "field {field} must be omitted: {body}");
        }

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/series/301", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let dto: CatalogSeriesDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(dto.details.title, "Space Journey");
        assert_eq!(dto.details.year, Some(2023));
        assert_eq!(dto.details.duration.as_deref(), Some("45 min"));
        assert_eq!(dto.details.genre.as_deref(), Some("Sci-Fi"));
        assert_eq!(dto.details.rating, Some(9.0));
        assert_eq!(dto.details.plot.as_deref(), Some("Series plot"));
        assert_eq!(dto.details.director.as_deref(), Some("Director B"));
        assert_eq!(dto.details.cast.as_deref(), Some("Cast A"));
        assert_eq!(dto.details.container_extension.as_deref(), Some("mkv"));
        assert_eq!(opened_picture(&env, dto.details.poster.as_deref().unwrap()), poster_url(301));
        assert_eq!(dto.details.backdrops.len(), 1);
        assert!(dto.episodes_loaded);
        assert_eq!(dto.seasons.len(), 2);
        assert_eq!(dto.seasons[0].season, 1);
        assert_eq!(
            dto.seasons[0].episodes.iter().map(|episode| episode.virtual_id).collect::<Vec<_>>(),
            vec![901, 902]
        );
        assert_eq!(dto.seasons[1].season, 2);
        assert_eq!(dto.seasons[1].episodes.iter().map(|episode| episode.virtual_id).collect::<Vec<_>>(), vec![903]);
        let pilot = &dto.seasons[0].episodes[0];
        assert_eq!(pilot.season, 1);
        assert_eq!(pilot.episode, 1);
        assert_eq!(pilot.title, "Pilot");
        assert_eq!(pilot.plot.as_deref(), Some("Episode plot"));
        assert_eq!(pilot.duration.as_deref(), Some("00:45:00"));
        assert_eq!(pilot.container_extension.as_deref(), Some("mkv"));
        assert_eq!(opened_picture(&env, pilot.still.as_deref().unwrap()), "http://192.168.1.20/ep901.jpg");

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/series/302", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let dto: CatalogSeriesDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(dto.details.title, "Unloaded Show");
        assert!(!dto.episodes_loaded);
        assert_eq!(dto.seasons, Vec::new());

        // A hidden series and a missing series answer identically.
        let (hidden_status, hidden_body) =
            request(&router, "GET", "/api/v1/me/catalog/series/301", &env.alice_token).await;
        let (missing_status, missing_body) =
            request(&router, "GET", "/api/v1/me/catalog/series/9999", &env.bob_token).await;
        assert_eq!(hidden_status, StatusCode::NOT_FOUND);
        assert_eq!(missing_status, StatusCode::NOT_FOUND);
        assert_eq!(hidden_body, missing_body);

        let (status, _) = request(&router, "GET", "/api/v1/me/catalog/series/201", &env.bob_token).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn m3u_only_target_catalog_with_sealed_pictures() {
        let env = setup_catalog_env();
        seed_m3u_disk(
            &env,
            "m3uonly",
            vec![
                m3u_item(
                    401,
                    "Movies",
                    "M3U Movie",
                    1,
                    PlaylistItemType::Video,
                    StreamProperties::Video(Box::new(video_props(401, "M3U Movie"))),
                ),
                m3u_item(
                    402,
                    "Series",
                    "M3U Show",
                    2,
                    PlaylistItemType::SeriesInfo,
                    StreamProperties::Series(Box::new(series_props(
                        402,
                        "M3U Show",
                        Some(vec![episode_item(901, 1, 1, "Pilot")]),
                    ))),
                ),
            ],
        );
        let router = catalog_router(&env);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/groups", &env.eve_token).await;
        assert_eq!(status, StatusCode::OK);
        let groups: Vec<CatalogGroupDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(groups, vec![CatalogGroupDto { group: "Movies".into(), count: 1 }]);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies", &env.eve_token).await;
        assert_eq!(status, StatusCode::OK);
        let page: CatalogTitlePageDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page_ids(&page), vec![401]);
        assert_eq!(opened_picture(&env, page.items[0].poster.as_deref().unwrap()), poster_url(401));

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/401", &env.eve_token).await;
        assert_eq!(status, StatusCode::OK);
        let dto: CatalogDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(dto.title, "M3U Movie");
        assert_eq!(dto.genre.as_deref(), Some("Drama"));
        assert_eq!(dto.video_codec.as_deref(), Some("h264"));
        assert_eq!(opened_picture(&env, dto.poster.as_deref().unwrap()), poster_url(401));
        assert_eq!(dto.backdrops.len(), 2);
        assert_eq!(opened_picture(&env, &dto.backdrops[0]), "http://192.168.1.20/back1.jpg");

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/series/402", &env.eve_token).await;
        assert_eq!(status, StatusCode::OK);
        let dto: CatalogSeriesDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(dto.details.title, "M3U Show");
        assert!(dto.episodes_loaded);
        assert_eq!(dto.seasons.len(), 1);
        assert_eq!(dto.seasons[0].episodes[0].virtual_id, 901);
        assert_eq!(
            opened_picture(&env, dto.seasons[0].episodes[0].still.as_deref().unwrap()),
            "http://192.168.1.20/ep901.jpg"
        );
    }

    #[tokio::test]
    async fn memory_cached_target_catalog() {
        let env = setup_catalog_env();
        let mut vod = BPlusTree::new();
        vod.insert(201, movie_item(201, "Movies", "Alpha Movie", 2));
        vod.insert(202, movie_item(202, "Movies", "beta Movie", 1));
        let mut id_mapping = BPlusTree::new();
        for vid in [201, 202] {
            id_mapping.insert(
                VirtualId::new(vid),
                VirtualIdRecord::new(
                    vid,
                    VirtualId::new(vid),
                    PlaylistItemType::Video,
                    VirtualId::new(0),
                    shared::model::UUIDType::default(),
                ),
            );
        }
        env.app_state.playlists.data.write().await.insert(
            "main".to_string(),
            TargetPlaylistStorage {
                xtream: Some(PlaylistXtreamStorage::from_trees(BPlusTree::new(), vod, BPlusTree::new())),
                m3u: None,
                id_mapping: Some(id_mapping),
            },
        );
        let router = catalog_router(&env);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/groups", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let groups: Vec<CatalogGroupDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(groups, vec![CatalogGroupDto { group: "Movies".into(), count: 2 }]);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let page: CatalogTitlePageDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page_ids(&page), vec![202, 201]);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/201", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let dto: CatalogDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(dto.title, "Alpha Movie");
        assert_eq!(dto.genre.as_deref(), Some("Drama"));
    }

    #[tokio::test]
    async fn catalog_invalid_parameters() {
        let env = setup_catalog_env();
        seed_movies(&env);
        let router = catalog_router(&env);

        for uri in [
            "/api/v1/me/catalog/movies?limit=abc",
            "/api/v1/me/catalog/movies?offset=-1",
            "/api/v1/me/catalog/movies/abc",
        ] {
            let (status, _) = request(&router, "GET", uri, &env.bob_token).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        }

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/0", &env.bob_token).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body, json!({ "error": "invalid_virtual_id" }));

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies?limit=9999", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let page: CatalogTitlePageDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page_ids(&page), vec![202, 201, 204, 203]);
        assert_eq!(page.next_offset, None);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies?offset=9999", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let page: CatalogTitlePageDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page, CatalogTitlePageDto { items: Vec::new(), next_offset: None });

        let (status, bytes) = request(&router, "HEAD", "/api/v1/me/catalog/movies", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, Vec::<u8>::new());
    }

    #[tokio::test]
    async fn catalog_group_match_is_exact_and_blank_counts_as_missing() {
        let env = setup_catalog_env();
        seed_xtream_disk(
            &env,
            XtreamCluster::Video,
            vec![movie_item(201, "Movies ", "Alpha Movie", 1), movie_item(202, "Movies", "Beta Movie", 2)],
        );
        let router = catalog_router(&env);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/groups", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let groups: Vec<CatalogGroupDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            groups,
            vec![
                CatalogGroupDto { group: "Movies ".into(), count: 1 },
                CatalogGroupDto { group: "Movies".into(), count: 1 },
            ]
        );

        for (uri, expected) in [
            ("/api/v1/me/catalog/movies?group=Movies%20", vec![201]),
            ("/api/v1/me/catalog/movies?group=Movies", vec![202]),
            ("/api/v1/me/catalog/movies?group=%20%20", vec![201, 202]),
            ("/api/v1/me/catalog/movies?group=", vec![201, 202]),
        ] {
            let (status, bytes) = request(&router, "GET", uri, &env.bob_token).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            let page: CatalogTitlePageDto = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(page_ids(&page), expected, "{uri}");
        }
    }

    #[tokio::test]
    async fn catalog_memory_prefers_xtream_when_target_has_xtream_output() {
        let env = setup_catalog_env();
        let mut m3u_tree = BPlusTree::new();
        m3u_tree.insert(
            201,
            m3u_item(
                201,
                "Movies",
                "M3U Alpha",
                1,
                PlaylistItemType::Video,
                StreamProperties::Video(Box::new(video_props(201, "M3U Alpha"))),
            ),
        );
        let mut vod = BPlusTree::new();
        vod.insert(202, movie_item(202, "Movies", "Xtream Beta", 1));
        let mut series_tree = BPlusTree::new();
        series_tree
            .insert(301, series_item(301, "Series", "Space Journey", 1, Some(vec![episode_item(901, 1, 1, "Pilot")])));
        env.app_state.playlists.data.write().await.insert(
            "main".to_string(),
            TargetPlaylistStorage {
                xtream: Some(PlaylistXtreamStorage::from_trees(BPlusTree::new(), vod, series_tree)),
                m3u: Some(m3u_tree),
                id_mapping: None,
            },
        );
        let router = catalog_router(&env);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/series/groups", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let groups: Vec<CatalogGroupDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(groups, vec![CatalogGroupDto { group: "Series".into(), count: 1 }]);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/series", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let page: CatalogTitlePageDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page_ids(&page), vec![301]);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let page: CatalogTitlePageDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page_ids(&page), vec![202]);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/series/301", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let dto: CatalogSeriesDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(dto.details.title, "Space Journey");
        assert!(dto.episodes_loaded);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/202", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let dto: CatalogDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(dto.title, "Xtream Beta");
    }

    #[tokio::test]
    async fn catalog_server_relative_picture_is_kept() {
        let env = setup_catalog_env();
        let mut item = movie_item(201, "Movies", "Alpha Movie", 1);
        item.logo = Arc::from("/api/v1/library/thumbnail/poster201.jpg");
        seed_xtream_disk(&env, XtreamCluster::Video, vec![item]);
        let router = catalog_router(&env);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/201", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let dto: CatalogDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(dto.poster.as_deref(), Some("/api/v1/library/thumbnail/poster201.jpg"));
    }

    #[tokio::test]
    async fn catalog_load_series_and_movie_once_and_persist() {
        let env = setup_catalog_env();
        let provider = CatalogProvider::start().await;
        wire_provider(&env, &provider.url);
        seed_xtream_disk(&env, XtreamCluster::Video, vec![bare_movie(201)]);
        seed_xtream_disk(&env, XtreamCluster::Series, vec![bare_series(301)]);
        let router = catalog_router(&env);

        // Without load, and on HEAD, the provider is never asked.
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/series/301", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let dto: CatalogSeriesDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert!(!dto.episodes_loaded);
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/201", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let movie: CatalogDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(movie.genre, None);
        let (status, bytes) = request(&router, "HEAD", "/api/v1/me/catalog/series/301?load=true", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, Vec::<u8>::new());
        assert_eq!(provider.take_actions(), Vec::<String>::new());

        // One provider request loads the series; episodes carry target virtual ids.
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/series/301?load=true", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let dto: CatalogSeriesDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert!(dto.episodes_loaded, "dto: {dto:?}");
        assert_eq!(dto.details.genre.as_deref(), Some("Sci-Fi"));
        assert_eq!(dto.seasons.len(), 1);
        let episodes = &dto.seasons[0].episodes;
        assert_eq!(episodes.len(), 2);
        assert!(episodes[0].title.ends_with("Pilot"), "title: {}", episodes[0].title);
        assert!(episodes[1].title.ends_with("Second"), "title: {}", episodes[1].title);
        assert!(episodes[0].virtual_id > 0 && episodes[0].virtual_id != 5551, "episode vid: {episodes:?}");
        assert!(episodes[1].virtual_id > 0 && episodes[1].virtual_id != 5552, "episode vid: {episodes:?}");
        assert_ne!(episodes[0].virtual_id, episodes[1].virtual_id);
        assert_eq!(opened_picture(&env, episodes[0].still.as_deref().unwrap()), "http://192.168.1.20/ep5551.jpg");
        let loaded_ids: Vec<u32> = episodes.iter().map(|episode| episode.virtual_id).collect();
        assert_eq!(provider.take_actions(), vec!["get_series_info".to_string()]);

        // The answer is stored: plain and repeated load requests ask nobody again.
        for uri in ["/api/v1/me/catalog/series/301", "/api/v1/me/catalog/series/301?load=true"] {
            let (status, bytes) = request(&router, "GET", uri, &env.bob_token).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            let stored: CatalogSeriesDetailsDto = serde_json::from_slice(&bytes).unwrap();
            assert!(stored.episodes_loaded, "{uri}");
            assert_eq!(
                stored.seasons[0].episodes.iter().map(|episode| episode.virtual_id).collect::<Vec<_>>(),
                loaded_ids,
                "{uri}"
            );
        }
        assert_eq!(provider.take_actions(), Vec::<String>::new());

        // One provider request loads the movie details, including the codec names.
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/201?load=true", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let movie: CatalogDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(movie.genre.as_deref(), Some("Drama"));
        assert_eq!(movie.plot.as_deref(), Some("Provider plot"));
        assert_eq!(movie.duration.as_deref(), Some("01:30:00"));
        assert_eq!(movie.video_codec.as_deref(), Some("hevc"));
        assert_eq!(movie.audio_codec.as_deref(), Some("aac"));
        assert_eq!(provider.take_actions(), vec!["get_vod_info".to_string()]);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/201?load=true", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let stored: CatalogDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(stored.genre.as_deref(), Some("Drama"));
        assert_eq!(provider.take_actions(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn catalog_load_stores_movie_details_in_an_m3u_only_target() {
        let env = setup_catalog_env();
        let provider = CatalogProvider::start().await;
        wire_provider(&env, &provider.url);
        {
            let mut sources = (*env.app_state.app_config.sources.load_full()).clone();
            sources.sources[1].inputs = vec!["provider".into()];
            env.app_state.app_config.sources.store(Arc::new(sources));
        }
        let bare = |vid: u32, title: &str| {
            let properties =
                StreamProperties::Video(Box::new(VideoStreamProperties { details: None, ..video_props(vid, title) }));
            m3u_item(vid, "Movies", title, vid, PlaylistItemType::Video, properties)
        };
        seed_m3u_disk(&env, "m3uonly", vec![bare(201, "Alpha Movie"), bare(202, "Beta Movie")]);
        let router = catalog_router(&env);

        for (uri, actions) in [
            ("/api/v1/me/catalog/movies/201?load=true", vec!["get_vod_info".to_string()]),
            ("/api/v1/me/catalog/movies/201?load=true", Vec::new()),
            ("/api/v1/me/catalog/movies/201", Vec::new()),
        ] {
            let (status, bytes) = request(&router, "GET", uri, &env.eve_token).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            let movie: CatalogDetailsDto = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(movie.title, "Alpha Movie");
            assert_eq!(movie.plot.as_deref(), Some("Provider plot"), "{uri}");
            assert_eq!(provider.take_actions(), actions, "{uri}");
        }

        // The list keeps its order and the other movie is untouched.
        let (_, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies", &env.eve_token).await;
        let page: CatalogTitlePageDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page_ids(&page), [201, 202]);
        let (_, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/202", &env.eve_token).await;
        let other: CatalogDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(other.plot, None);
    }

    #[tokio::test]
    async fn catalog_load_failure_answers_stored_part() {
        let env = setup_catalog_env();
        let provider = CatalogProvider::start().await;
        wire_provider(&env, &provider.url);
        provider.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        seed_xtream_disk(&env, XtreamCluster::Video, vec![bare_movie(201)]);
        seed_xtream_disk(&env, XtreamCluster::Series, vec![bare_series(301)]);
        let router = catalog_router(&env);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/series/301?load=true", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let dto: CatalogSeriesDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(dto.details.title, "Space Journey");
        assert!(!dto.episodes_loaded);
        assert_eq!(dto.seasons, Vec::new());
        assert_eq!(provider.take_actions(), vec!["get_series_info".to_string()]);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/201?load=true", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let movie: CatalogDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(movie.title, "Alpha Movie");
        assert_eq!(movie.genre, None);
        assert_eq!(provider.take_actions(), vec!["get_vod_info".to_string()]);
    }

    #[tokio::test]
    async fn catalog_load_deselected_group_answers_not_found() {
        let env = setup_catalog_env();
        {
            let config = env.app_state.app_config.config.load();
            let storage_dir = config.storage_dir.clone();
            let web_ui = config.web_ui.clone();
            drop(config);
            env.app_state.app_config.config.store(Arc::new(Config {
                storage_dir,
                web_ui,
                user_config_dir: Some(env.dir.path().join("users").to_string_lossy().into_owned()),
                ..Default::default()
            }));
        }
        let provider = CatalogProvider::start().await;
        wire_provider(&env, &provider.url);
        provider.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        seed_xtream_disk(&env, XtreamCluster::Video, vec![bare_movie(201)]);
        let user_dir =
            tuliprox_repository::get_user_storage_path(&env.app_state.app_config.config.load(), "bob").unwrap();
        let blacklist = tuliprox_repository::user_get_blacklist_path(&user_dir, TargetType::Xtream);
        provider.arm_deselect(blacklist);
        let router = catalog_router(&env);

        // The provider answers while the Movies group is deselected for bob.
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/201?load=true", &env.bob_token).await;
        assert_eq!(provider.take_actions(), vec!["get_vod_info".to_string()]);
        assert_eq!(status, StatusCode::NOT_FOUND);
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body, json!({ "error": "not_found" }));

        let (status, _) = request(&router, "GET", "/api/v1/me/catalog/movies/201", &env.bob_token).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn m3u_movies_from_an_input_outside_the_target_stay_hidden() {
        let env = setup_catalog_env();
        let mut gone = m3u_item(
            402,
            "Movies",
            "Gone Movie",
            2,
            PlaylistItemType::Video,
            StreamProperties::Video(Box::new(video_props(402, "Gone Movie"))),
        );
        gone.input_name = Arc::from("gone");
        seed_m3u_disk(
            &env,
            "m3uonly",
            vec![
                m3u_item(
                    401,
                    "Movies",
                    "Kept Movie",
                    1,
                    PlaylistItemType::Video,
                    StreamProperties::Video(Box::new(video_props(401, "Kept Movie"))),
                ),
                gone,
            ],
        );
        let router = catalog_router(&env);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/groups", &env.eve_token).await;
        assert_eq!(status, StatusCode::OK);
        let groups: Vec<CatalogGroupDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(groups, vec![CatalogGroupDto { group: "Movies".into(), count: 1 }]);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies", &env.eve_token).await;
        assert_eq!(status, StatusCode::OK);
        let page: CatalogTitlePageDto = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(page_ids(&page), vec![401]);

        let (hidden_status, hidden_body) =
            request(&router, "GET", "/api/v1/me/catalog/movies/402", &env.eve_token).await;
        let (missing_status, missing_body) =
            request(&router, "GET", "/api/v1/me/catalog/movies/9999", &env.eve_token).await;
        assert_eq!(hidden_status, StatusCode::NOT_FOUND);
        assert_eq!(hidden_status, missing_status);
        assert_eq!(hidden_body, missing_body);

        let (status, _) = request(&router, "GET", "/api/v1/me/catalog/movies/401", &env.eve_token).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn catalog_load_checks_visibility_and_parameters_before_provider() {
        let env = setup_catalog_env();
        let provider = CatalogProvider::start().await;
        wire_provider(&env, &provider.url);
        seed_xtream_disk(&env, XtreamCluster::Video, vec![bare_movie(201)]);
        seed_xtream_disk(&env, XtreamCluster::Series, vec![bare_series(301)]);
        let router = catalog_router(&env);

        // Filtered out for Alice, wrong cluster for Dave, no web player for Carol: no provider request.
        let (status, _) = request(&router, "GET", "/api/v1/me/catalog/series/301?load=true", &env.alice_token).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = request(&router, "GET", "/api/v1/me/catalog/series/301?load=true", &env.dave_token).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, bytes) =
            request(&router, "GET", "/api/v1/me/catalog/series/301?load=true", &env.carol_token).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body, json!({ "error": "forbidden" }));
        let (status, _) = request(&router, "GET", "/api/v1/me/catalog/series/9999?load=true", &env.bob_token).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = request(&router, "GET", "/api/v1/me/catalog/series/301?load=banana", &env.bob_token).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(provider.take_actions(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn catalog_sealed_picture_route_needs_no_web_ui_permission() {
        let env = setup_catalog_env();
        let provider = CatalogProvider::start().await;
        wire_provider(&env, &provider.url);
        // The mock provider also acts as the configured proxy, so the sealed poster
        // (an unresolvable provider host) is fetched through it like in production.
        {
            let config = env.app_state.app_config.config.load();
            let storage_dir = config.storage_dir.clone();
            let web_ui = config.web_ui.clone();
            drop(config);
            env.app_state.app_config.config.store(Arc::new(Config {
                storage_dir,
                web_ui,
                proxy: Some(crate::model::ProxyConfig { url: provider.url.clone(), username: None, password: None }),
                ..Default::default()
            }));
            crate::api::model::reload_http_clients(&env.app_state.http_clients, &env.app_state.app_config)
                .expect("reload http clients");
        }
        let mut item = movie_item(201, "Movies", "Alpha Movie", 1);
        item.logo = Arc::from("http://origin-prov.invalid:8080/poster201.jpg");
        seed_xtream_disk(&env, XtreamCluster::Video, vec![item]);
        let router = catalog_router(&env);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/201", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let dto: CatalogDetailsDto = serde_json::from_slice(&bytes).unwrap();
        let poster = dto.poster.unwrap();
        assert_eq!(opened_picture(&env, &poster), "http://origin-prov.invalid:8080/poster201.jpg");
        let token = poster.strip_prefix("/api/v1/playlist/resource/").unwrap().to_string();

        let public = axum::Router::new()
            .nest(
                "/api/v1",
                crate::api::endpoints::v1_api_playlist::v1_api_playlist_register_public(axum::Router::new()),
            )
            .with_state(Arc::clone(&env.app_state));
        let req = Request::builder()
            .method("GET")
            .uri(format!("/api/v1/playlist/resource/{token}"))
            .body(Body::empty())
            .unwrap();
        let res = public.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = to_bytes(res.into_body(), 262_144).await.unwrap();
        assert_eq!(bytes.as_ref(), b"poster-bytes");
    }

    fn movie_item_added(vid: u32, group: &str, title: &str, ordinal: u32, added: &str) -> XtreamPlaylistItem {
        let mut item = movie_item(vid, group, title, ordinal);
        if let Some(StreamProperties::Video(video)) = &mut item.additional_properties {
            video.added = Arc::from(added);
        }
        item
    }

    fn series_item_added(vid: u32, group: &str, title: &str, ordinal: u32, added: &str) -> XtreamPlaylistItem {
        let mut episode = episode_item(901, 1, 1, "Pilot");
        episode.added = Arc::from(added);
        series_item(vid, group, title, ordinal, Some(vec![episode]))
    }

    fn title_ids(titles: &[CatalogTitleDto]) -> Vec<u32> { titles.iter().map(|title| title.virtual_id).collect() }

    fn movie_genre_rating(
        vid: u32,
        group: &str,
        title: &str,
        ordinal: u32,
        genre: Option<&str>,
        rating: Option<f64>,
    ) -> XtreamPlaylistItem {
        let mut item = movie_item(vid, group, title, ordinal);
        if let Some(StreamProperties::Video(video)) = &mut item.additional_properties {
            video.rating = rating;
            if let Some(details) = &mut video.details {
                details.genre = genre.map(Arc::from);
            }
        }
        item
    }

    fn series_genre_rating(
        vid: u32,
        group: &str,
        title: &str,
        ordinal: u32,
        genre: Option<&str>,
        rating: f64,
    ) -> XtreamPlaylistItem {
        let mut item = series_item(vid, group, title, ordinal, None);
        if let Some(StreamProperties::Series(series)) = &mut item.additional_properties {
            series.genre = genre.map(Arc::from);
            series.rating = rating;
        }
        item
    }

    fn m3u_genre_rating(
        vid: u32,
        group: &str,
        title: &str,
        ordinal: u32,
        genre: Option<&str>,
        rating: f64,
    ) -> M3uPlaylistItem {
        let mut item = m3u_item(
            vid,
            group,
            title,
            ordinal,
            PlaylistItemType::Video,
            StreamProperties::Video(Box::new(video_props(vid, title))),
        );
        if let Some(StreamProperties::Video(video)) = &mut item.additional_properties {
            video.rating = Some(rating);
            if let Some(details) = &mut video.details {
                details.genre = genre.map(Arc::from);
            }
        }
        item
    }

    #[tokio::test]
    async fn catalog_list_compares_and_sorts() {
        let env = setup_catalog_env();
        let movie = |vid, group, title, ordinal, rating, year: Option<u32>| {
            let mut item = movie_item_added(vid, group, title, ordinal, &(1000 + vid).to_string());
            if let Some(StreamProperties::Video(video)) = &mut item.additional_properties {
                video.rating = rating;
                video.details = None;
                video.year = year;
            }
            item
        };
        seed_xtream_disk(
            &env,
            XtreamCluster::Video,
            vec![
                movie(201, "Movies", "beta", 1, Some(7.3), Some(2001)),
                movie(202, "Movies", "Alpha", 2, None, Some(1999)),
                movie(203, "Docs", "Gamma", 3, Some(9.1), None),
                movie(206, "Old", "Zeta (1950)", 6, Some(2.0), None),
                movie(204, "Movies", "Delta 7", 4, Some(7.3), Some(2010)),
                movie(205, "Movies", "Epsilon", 5, Some(4.0), Some(2001)),
            ],
        );
        let router = catalog_router(&env);
        let list = |query: &'static str| {
            let (router, token) = (router.clone(), env.bob_token.clone());
            async move {
                let uri = format!("/api/v1/me/catalog/movies?{query}");
                let (status, bytes) = request(&router, "GET", &uri, &token).await;
                assert_eq!(status, StatusCode::OK, "{query}");
                let page: CatalogTitlePageDto = serde_json::from_slice(&bytes).unwrap();
                (title_ids(&page.items), page.next_offset)
            }
        };
        for (query, expected) in [
            ("field=rating_gt&search=7", vec![201, 203, 204]),
            ("field=rating_eq&search=7", vec![201, 204]),
            ("field=rating_lt&search=7.3", vec![205, 206]),
            ("field=year_gt&search=2001", vec![204]),
            ("field=year_eq&search=2001", vec![201, 205]),
            ("field=year_lt&search=2001", vec![202, 206]),
            ("field=year_eq&search=1950", vec![206]),
            ("field=year_eq&search=2001&group=Docs", vec![]),
            ("field=title&search=movies", vec![]),
            ("field=title&search=7", vec![204]),
            ("field=title&regex=true&search=%5E(alpha%7Cbeta)%24", vec![201, 202]),
            ("regex=true&search=%5Edocs%24", vec![203]),
            ("sort=title", vec![202, 201, 204, 205, 203, 206]),
            ("sort=title&order=desc", vec![206, 203, 205, 204, 201, 202]),
            ("sort=rating&order=desc", vec![203, 201, 204, 205, 206, 202]),
            ("sort=rating", vec![206, 205, 201, 204, 203, 202]),
            ("sort=year&order=desc", vec![204, 201, 205, 202, 206, 203]),
            ("sort=added&order=desc", vec![206, 205, 204, 203, 202, 201]),
            ("sort=year&field=rating_eq&search=7", vec![201, 204]),
        ] {
            assert_eq!(list(query).await, (expected, None), "{query}");
        }
        assert_eq!(list("sort=title&limit=2").await, (vec![202, 201], Some(2)));
        assert_eq!(list("sort=title&limit=2&offset=2").await, (vec![204, 205], Some(4)));
        assert_eq!(list("sort=title&limit=2&offset=4").await, (vec![203, 206], None));
        assert_eq!(list("sort=title&limit=2&offset=9").await, (vec![], None));

        for query in ["field=year_gt&search=new", "regex=true&search=(", "sort=size", "field=actor&search=a"] {
            let uri = format!("/api/v1/me/catalog/movies?{query}");
            assert_eq!(request(&router, "GET", &uri, &env.bob_token).await.0, StatusCode::BAD_REQUEST, "{query}");
        }
    }

    #[tokio::test]
    async fn catalog_newest_order_limit_filter_and_rights() {
        let env = setup_catalog_env();
        let mut bare = movie_item(206, "Movies", "Bare Movie", 6);
        bare.additional_properties = None;
        seed_xtream_disk(
            &env,
            XtreamCluster::Video,
            vec![
                movie_item_added(201, "Movies", "Alpha Movie", 4, "100"),
                movie_item_added(202, "Movies", "Beta Movie", 3, "300"),
                movie_item_added(203, "Docs", "Gamma Doc", 2, "200"),
                movie_item_added(204, "Movies", "Delta Movie", 1, "300"),
                movie_item_added(205, "Movies", "Broken Movie", 5, "not-a-number"),
                bare,
            ],
        );
        // A series that was never resolved has no episodes, only the date of its last change.
        let mut changed = series_item(304, "Series", "Changed Show", 4, None);
        if let Some(StreamProperties::Series(series)) = changed.additional_properties.as_mut() {
            series.last_modified = Some("20".into());
        }
        seed_xtream_disk(
            &env,
            XtreamCluster::Series,
            vec![
                series_item_added(301, "Series", "Old Show", 2, "10"),
                series_item_added(302, "Series", "New Show", 1, "30"),
                series_item(303, "Series", "Undated Show", 3, None),
                changed,
            ],
        );
        let router = catalog_router(&env);

        // Highest added first; the tie at 300 keeps the higher virtual id first.
        // The unreadable and missing added values never appear.
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/newest", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let titles: Vec<CatalogTitleDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(title_ids(&titles), vec![204, 202, 203, 201]);
        assert_eq!(titles[0].added.as_deref(), Some("300"));
        assert_eq!(opened_picture(&env, titles[0].poster.as_deref().unwrap()), poster_url(204));

        for (uri, expected) in [
            ("/api/v1/me/catalog/movies/newest?limit=2", vec![204, 202]),
            ("/api/v1/me/catalog/movies/newest?limit=9999", vec![204, 202, 203, 201]),
            ("/api/v1/me/catalog/movies/newest?limit=0", vec![204]),
        ] {
            let (status, bytes) = request(&router, "GET", uri, &env.bob_token).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            let titles: Vec<CatalogTitleDto> = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(title_ids(&titles), expected, "{uri}");
        }

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/series/newest", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let titles: Vec<CatalogTitleDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(title_ids(&titles), vec![302, 304, 301]);
        assert_eq!(titles[0].added.as_deref(), Some("30"));
        assert_eq!(titles[1].added.as_deref(), Some("20"));
        assert_eq!(titles[2].added.as_deref(), Some("10"));
        assert_eq!(titles[0].year, Some(2023));
        assert_eq!(opened_picture(&env, titles[0].poster.as_deref().unwrap()), poster_url(302));

        // Alice sees the Movies group only; Dave has no series cluster.
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/newest", &env.alice_token).await;
        assert_eq!(status, StatusCode::OK);
        let titles: Vec<CatalogTitleDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(title_ids(&titles), vec![204, 202, 201]);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/series/newest", &env.dave_token).await;
        assert_eq!(status, StatusCode::OK);
        let titles: Vec<CatalogTitleDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(titles, Vec::<CatalogTitleDto>::new());

        // Carol has no web player right.
        for uri in ["/api/v1/me/catalog/movies/newest", "/api/v1/me/catalog/series/newest"] {
            let (status, bytes) = request(&router, "GET", uri, &env.carol_token).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body, json!({ "error": "forbidden" }), "{uri}");
        }

        let (status, _) = request(&router, "GET", "/api/v1/me/catalog/movies/newest?limit=abc", &env.bob_token).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, bytes) = request(&router, "HEAD", "/api/v1/me/catalog/movies/newest", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, Vec::<u8>::new());
    }

    #[tokio::test]
    async fn catalog_newest_m3u_only_and_memory_cache() {
        let env = setup_catalog_env();
        let mut old = m3u_item(
            401,
            "Movies",
            "Old M3U Movie",
            1,
            PlaylistItemType::Video,
            StreamProperties::Video(Box::new(video_props(401, "Old M3U Movie"))),
        );
        if let Some(StreamProperties::Video(video)) = &mut old.additional_properties {
            video.added = Arc::from("5");
        }
        let mut new = m3u_item(
            402,
            "Movies",
            "New M3U Movie",
            2,
            PlaylistItemType::Video,
            StreamProperties::Video(Box::new(video_props(402, "New M3U Movie"))),
        );
        if let Some(StreamProperties::Video(video)) = &mut new.additional_properties {
            video.added = Arc::from("9");
        }
        seed_m3u_disk(&env, "m3uonly", vec![old, new]);

        let mut vod = BPlusTree::new();
        vod.insert(201, movie_item_added(201, "Movies", "Alpha Movie", 1, "10"));
        vod.insert(202, movie_item_added(202, "Movies", "Beta Movie", 2, "20"));
        env.app_state.playlists.data.write().await.insert(
            "main".to_string(),
            TargetPlaylistStorage {
                xtream: Some(PlaylistXtreamStorage::from_trees(BPlusTree::new(), vod, BPlusTree::new())),
                m3u: None,
                id_mapping: None,
            },
        );
        let router = catalog_router(&env);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/newest", &env.eve_token).await;
        assert_eq!(status, StatusCode::OK);
        let titles: Vec<CatalogTitleDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(title_ids(&titles), vec![402, 401]);
        assert_eq!(opened_picture(&env, titles[0].poster.as_deref().unwrap()), poster_url(402));

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/newest", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let titles: Vec<CatalogTitleDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(title_ids(&titles), vec![202, 201]);
    }

    #[tokio::test]
    async fn catalog_related_order_hidden_unknown_and_no_genre() {
        let env = setup_catalog_env();
        seed_xtream_disk(
            &env,
            XtreamCluster::Video,
            vec![
                movie_genre_rating(201, "Movies", "Target Movie", 1, Some("Drama, Thriller"), Some(8.0)),
                movie_genre_rating(208, "Movies", "Early Movie", 2, Some("Drama"), Some(9.0)),
                movie_genre_rating(202, "Movies", "Late Movie", 3, Some("drama"), Some(9.0)),
                movie_genre_rating(203, "Movies", "Slash Movie", 4, Some("thriller / Action"), Some(7.0)),
                movie_genre_rating(204, "Movies", "Both Movie", 5, Some("Action & Drama \u{60c} Thriller"), Some(5.0)),
                movie_genre_rating(207, "Movies", "Rated Movie", 6, Some("DRAMA; thriller"), Some(9.5)),
                movie_genre_rating(205, "Movies", "Other Movie", 7, Some("Comedy"), Some(10.0)),
                movie_genre_rating(206, "Docs", "Hidden Movie", 8, Some("Drama, Thriller"), Some(10.0)),
                movie_genre_rating(209, "Movies", "Genreless Movie", 9, None, Some(10.0)),
                movie_genre_rating(210, "Movies", "No Genre Target", 10, None, Some(8.0)),
            ],
        );
        let router = catalog_router(&env);

        // Two shared genres beat one; then the higher rating; equal ratings keep playlist order.
        // Titles of the same group without a genre follow. The target itself and titles with
        // other genres never appear.
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/201/related", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let titles: Vec<CatalogTitleDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(title_ids(&titles), vec![206, 207, 204, 208, 202, 203, 209, 210]);
        assert_eq!(opened_picture(&env, titles[0].poster.as_deref().unwrap()), poster_url(206));

        // Alice may only see the Movies group: the hidden title stays out.
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/201/related", &env.alice_token).await;
        assert_eq!(status, StatusCode::OK);
        let titles: Vec<CatalogTitleDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(title_ids(&titles), vec![207, 204, 208, 202, 203, 209, 210]);

        // A hidden target answers like an absent one, as in the details route.
        let (hidden_status, hidden_body) =
            request(&router, "GET", "/api/v1/me/catalog/movies/206/related", &env.alice_token).await;
        let (missing_status, missing_body) =
            request(&router, "GET", "/api/v1/me/catalog/movies/9999/related", &env.bob_token).await;
        assert_eq!(hidden_status, StatusCode::NOT_FOUND);
        assert_eq!(missing_status, StatusCode::NOT_FOUND);
        assert_eq!(hidden_body, missing_body);
        let body: Value = serde_json::from_slice(&missing_body).unwrap();
        assert_eq!(body, json!({ "error": "not_found" }));

        // A target without a genre gets the titles of its group.
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/210/related", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let titles: Vec<CatalogTitleDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(title_ids(&titles), vec![205, 209, 207, 208, 202, 201, 203, 204]);

        // Carol has no web player right; id 0 is a parameter error like in the details route.
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/201/related", &env.carol_token).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body, json!({ "error": "forbidden" }));
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/0/related", &env.bob_token).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body, json!({ "error": "invalid_virtual_id" }));
    }

    #[tokio::test]
    async fn catalog_related_series_and_limit() {
        let env = setup_catalog_env();
        seed_xtream_disk(
            &env,
            XtreamCluster::Series,
            vec![
                series_genre_rating(301, "Series", "Target Show", 1, Some("Sci-Fi, Drama"), 8.0),
                series_genre_rating(302, "Series", "Both Show", 2, Some("Drama / Sci-Fi"), 5.0),
                series_genre_rating(303, "Series", "One Show", 3, Some("sci-fi"), 9.5),
                series_genre_rating(304, "Series", "Other Show", 4, Some("Comedy"), 10.0),
                series_genre_rating(305, "Series", "Genreless Show", 5, None, 10.0),
            ],
        );
        let mut movies = vec![movie_genre_rating(401, "Movies", "Target Movie", 1, Some("Drama"), Some(8.0))];
        for index in 0..25_u32 {
            let vid = 500 + index;
            movies.push(movie_genre_rating(
                vid,
                "Movies",
                &format!("Related {index}"),
                index + 2,
                Some("Drama"),
                Some(8.5),
            ));
        }
        seed_xtream_disk(&env, XtreamCluster::Video, movies);
        let router = catalog_router(&env);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/series/301/related", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let titles: Vec<CatalogTitleDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(title_ids(&titles), vec![302, 303, 305]);

        // Only the best twenty of the twenty-five matches stay.
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/401/related", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let titles: Vec<CatalogTitleDto> = serde_json::from_slice(&bytes).unwrap();
        let expected: Vec<u32> = (500..520).collect();
        assert_eq!(title_ids(&titles), expected);
    }

    #[tokio::test]
    async fn catalog_related_m3u_only() {
        let env = setup_catalog_env();
        seed_m3u_disk(
            &env,
            "m3uonly",
            vec![
                m3u_genre_rating(401, "Movies", "Target Movie", 1, Some("Drama, Thriller"), 8.0),
                m3u_genre_rating(402, "Movies", "Both Movie", 2, Some("thriller & drama"), 5.0),
                m3u_genre_rating(403, "Movies", "One Movie", 3, Some("Drama"), 9.5),
                m3u_genre_rating(404, "Movies", "Other Movie", 4, Some("Comedy"), 10.0),
            ],
        );
        let router = catalog_router(&env);

        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/movies/401/related", &env.eve_token).await;
        assert_eq!(status, StatusCode::OK);
        let titles: Vec<CatalogTitleDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(title_ids(&titles), vec![402, 403]);
        assert_eq!(opened_picture(&env, titles[0].poster.as_deref().unwrap()), poster_url(402));
    }

    #[tokio::test]
    async fn catalog_series_failed_read_is_cached_per_target_and_cleared_on_expiry_or_update() {
        let env = setup_catalog_env();
        let provider = CatalogProvider::start().await;
        wire_provider(&env, &provider.url);
        provider.fail.store(true, std::sync::atomic::Ordering::SeqCst);
        seed_xtream_disk(&env, XtreamCluster::Series, vec![bare_series(301)]);
        let router = catalog_router(&env);

        // First failed load asks the provider once.
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/series/301?load=true", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let dto: CatalogSeriesDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert!(!dto.episodes_loaded);
        assert_eq!(provider.take_actions(), vec!["get_series_info".to_string()]);

        // Repeated view within the cooldown answers immediately with stored data without asking the provider.
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/series/301?load=true", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let dto: CatalogSeriesDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert!(!dto.episodes_loaded);
        assert_eq!(provider.take_actions(), Vec::<String>::new());

        // A playlist update of the target clears the failed-read entry; a successful read loads episodes.
        provider.fail.store(false, std::sync::atomic::Ordering::SeqCst);
        env.app_state.playlists.bump_failover_group_generation("main");
        let (status, bytes) = request(&router, "GET", "/api/v1/me/catalog/series/301?load=true", &env.bob_token).await;
        assert_eq!(status, StatusCode::OK);
        let dto: CatalogSeriesDetailsDto = serde_json::from_slice(&bytes).unwrap();
        assert!(dto.episodes_loaded);
        assert_eq!(provider.take_actions(), vec!["get_series_info".to_string()]);
    }

    #[tokio::test]
    async fn catalog_series_concurrent_loads_coalesce_into_one_provider_request() {
        for fail_provider in [false, true] {
            let env = setup_catalog_env();
            let (started_tx, mut started_rx) = tokio::sync::watch::channel(false);
            let (release_tx, release_rx) = tokio::sync::watch::channel(false);
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let calls_srv = Arc::clone(&calls);
            let provider_router = axum::Router::new().fallback(move || {
                let started_tx = started_tx.clone();
                let mut release_rx = release_rx.clone();
                let calls = Arc::clone(&calls_srv);
                async move {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = started_tx.send(true);
                    let _ = release_rx.wait_for(|&released| released).await;
                    if fail_provider {
                        axum::Json(json!({})).into_response()
                    } else {
                        axum::Json(provider_series_info()).into_response()
                    }
                }
            });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server_task = tokio::spawn(async move { axum::serve(listener, provider_router).await.unwrap() });
            wire_provider(&env, &url);
            seed_xtream_disk(&env, XtreamCluster::Series, vec![bare_series(301)]);
            let router = catalog_router(&env);

            let r1 = router.clone();
            let t1 = env.bob_token.clone();
            let h1 =
                tokio::spawn(async move { request(&r1, "GET", "/api/v1/me/catalog/series/301?load=true", &t1).await });

            tokio::time::timeout(std::time::Duration::from_secs(5), started_rx.wait_for(|&started| started))
                .await
                .expect("first request reached provider")
                .unwrap();

            let r2 = router.clone();
            let t2 = env.bob_token.clone();
            let h2 =
                tokio::spawn(async move { request(&r2, "GET", "/api/v1/me/catalog/series/301?load=true", &t2).await });

            tokio::task::yield_now().await;
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

            let _ = release_tx.send(true);
            let (s1, b1) = tokio::time::timeout(std::time::Duration::from_secs(5), h1).await.unwrap().unwrap();
            let (s2, b2) = tokio::time::timeout(std::time::Duration::from_secs(5), h2).await.unwrap().unwrap();
            assert_eq!(s1, StatusCode::OK);
            assert_eq!(s2, StatusCode::OK);
            let d1: CatalogSeriesDetailsDto = serde_json::from_slice(&b1).unwrap();
            let d2: CatalogSeriesDetailsDto = serde_json::from_slice(&b2).unwrap();
            assert_eq!(d1.episodes_loaded, !fail_provider);
            assert_eq!(d2.episodes_loaded, !fail_provider);
            assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            server_task.abort();
        }
    }
}
