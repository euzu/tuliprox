use crate::{
    get_file_path_for_db_index, user_get_bouquet_filter, xtream_get_file_path, xtream_get_item_for_stream_id,
    xtream_get_storage_path, BPlusTreeQuery, LockedReceiverStream, PlaylistStorageState, ReplayAvailability,
    UserBouquetFilter,
};
use futures::{Stream, StreamExt};
use log::error;
use shared::{
    error::TuliproxError,
    model::{ClusterFlags, StreamProperties, TargetType, XtreamCluster, XtreamMappingOptions, XtreamPlaylistItem},
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    num::NonZeroU16,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::{sync::mpsc, task};
use tuliprox_core::{
    model::{
        xtream_mapping_option_from_target_options, AppConfig, ConfigTarget, MovieGuideChannels, MovieLink,
        ProxyUserCredentials, VodCatalogueSources, VodCatchupChannels,
    },
    utils::{prepare_xtream_resource_hosts, FileReadGuard},
};

#[cfg(feature = "test-support")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayListingStage {
    SelectedLive,
    ResolvedReplay,
}

#[cfg(feature = "test-support")]
tokio::task_local! {
    pub static REPLAY_LISTING_PAUSE: (ReplayListingStage, usize, Arc<tokio::sync::Barrier>);
}

#[cfg(feature = "test-support")]
impl ReplayListingStage {
    async fn pause(self, attempt: usize) {
        if let Ok(Some(barrier)) = REPLAY_LISTING_PAUSE
            .try_with(|(stage, until, barrier)| (*stage == self && attempt <= *until).then(|| Arc::clone(barrier)))
        {
            barrier.wait().await;
            barrier.wait().await;
        }
    }
}

enum XtreamPlaylistIteratorInner {
    Disk(LockedReceiverStream<Result<(XtreamPlaylistItem, bool), TuliproxError>>),
    Memory(std::vec::IntoIter<XtreamPlaylistItem>),
}

pub struct XtreamPlaylistIterator {
    inner: XtreamPlaylistIteratorInner,
}

#[derive(Default)]
pub(crate) struct LiveGuideScope {
    pub(crate) metadata_ids: BTreeSet<Arc<str>>,
    pub(crate) replay_windows: BTreeMap<Arc<str>, NonZeroU16>,
}

/// Bouquet and content filter of one user for one Xtream cluster.
///
/// The playlist iterator and the single-item lookup below have to answer with the same item for
/// the same user, so the per-item checks live here and both use them.
pub(crate) struct XtreamItemFilter {
    pub(crate) cluster: XtreamCluster,
    pub(crate) category_id: Option<u32>,
    pub(crate) bouquet_filter: Option<UserBouquetFilter>,
    pub(crate) vod_sources: Option<VodCatalogueSources>,
    pub(crate) user_filter: Option<Arc<shared::foundation::Filter>>,
}

impl XtreamItemFilter {
    pub(crate) async fn new(
        app: &AppConfig,
        target: &ConfigTarget,
        cluster: XtreamCluster,
        category_id: Option<u32>,
        user: &ProxyUserCredentials,
    ) -> Option<Self> {
        if !user.allows_cluster(cluster)
            || (cluster == XtreamCluster::Live
                && app.skipped_playlist_clusters(&target.name).contains(ClusterFlags::Live))
        {
            return None;
        }
        let vod_sources = (cluster == XtreamCluster::Video).then(|| app.vod_catalogue_sources(&target.name));
        if vod_sources.as_ref().is_some_and(VodCatalogueSources::is_empty) {
            return None;
        }
        let bouquet_filter = user_get_bouquet_filter(app, &user.username, TargetType::Xtream, cluster).await;
        Some(Self {
            cluster,
            category_id: category_id.filter(|&cid| cid > 0),
            bouquet_filter,
            vod_sources,
            user_filter: user.t_filter.clone(),
        })
    }

    pub(crate) fn matches(&self, item: &XtreamPlaylistItem) -> bool {
        crate::playlist_mem_cache::is_cluster_order_eligible(self.cluster, item.item_type)
            && self.vod_sources.as_ref().is_none_or(|sources| sources.owner_of(&item.input_name).is_some())
            && self.category_id.is_none_or(|id| id == item.category_id)
            && self.bouquet_filter.as_ref().is_none_or(|filter| filter.allows(&item.group))
            // Apply the effective per-user content filter after reading the published item.
            && self.user_filter.as_ref().is_none_or(|filter| {
                let pli = shared::model::PlaylistItem::from(item);
                filter.filter(&shared::foundation::ValueProvider { pli: &pli, match_as_ascii: false })
            })
    }
}

fn stream_playlist_entries(
    xtream_path: &std::path::Path,
    index_path: &std::path::Path,
    cluster: XtreamCluster,
    item_filter: &XtreamItemFilter,
    tx: &mpsc::Sender<Result<(XtreamPlaylistItem, bool), TuliproxError>>,
) {
    let mut pending: Option<XtreamPlaylistItem> = None;
    let visit_result = crate::visit_xtream_cluster_entries(xtream_path, index_path, cluster, |_key, item| {
        if !item_filter.matches(&item) {
            return true;
        }

        if let Some(prev) = pending.replace(item) {
            if tx.blocking_send(Ok((prev, true))).is_err() {
                return false;
            }
        }
        true
    });

    if let Err(err) = visit_result {
        error!("Failed to open Xtream playlist DB {} (cluster {cluster}): {err}", xtream_path.display());
        let _ = tx.blocking_send(Err(err));
        return;
    }

    if let Some(last) = pending {
        let _ = tx.blocking_send(Ok((last, false)));
    }
}

impl XtreamPlaylistIterator {
    fn empty() -> Self { Self { inner: XtreamPlaylistIteratorInner::Memory(Vec::new().into_iter()) } }

    pub async fn new(
        cluster: XtreamCluster,
        app_config: &AppConfig,
        playlists: &PlaylistStorageState,
        target: &ConfigTarget,
        category_id: Option<u32>,
        user: &ProxyUserCredentials,
    ) -> Result<Self, TuliproxError> {
        debug_assert!(target.get_xtream_output().is_some());
        let Some(item_filter) = XtreamItemFilter::new(app_config, target, cluster, category_id, user).await else {
            return Ok(Self::empty());
        };
        Self::with_filter(app_config, playlists, target, Arc::new(item_filter)).await
    }

    /// Keep the rows and their archive flags from one publication. The disk scan must finish
    /// before the EPG/Video lookup; its second reader pins Live for the streamed response.
    async fn with_replay(
        app: &Arc<AppConfig>,
        playlists: &PlaylistStorageState,
        target: &ConfigTarget,
        user: &ProxyUserCredentials,
        filter: &Arc<XtreamItemFilter>,
        channels: &VodCatchupChannels<'_>,
    ) -> Result<(Self, ReplayAvailability), TuliproxError> {
        let open = || Self::with_filter(app, playlists, target, Arc::clone(filter));
        let now = chrono::Utc::now().timestamp();
        let mut attempt = 1;
        loop {
            // The observation waits until a running target publication is complete: the publisher
            // holds the guide publication lock from its first file write to the memory cache swap.
            // A Live listing with VOD replay may therefore wait for the whole publish, so rows and
            // replay flags come from one publication.
            let publication = match crate::playlist_repository::observe_guide_publication(app, target).await {
                Ok(publication) => publication,
                Err(err) => {
                    log::debug!("Cannot observe the guide publication for {}: {err}", target.name);
                    return Ok((open().await?, ReplayAvailability::configured(channels)));
                }
            };
            let (ready, scope) = open().await?.into_guide_scope(None, Some(channels)).await;
            #[cfg(feature = "test-support")]
            ReplayListingStage::SelectedLive.pause(attempt).await;
            let read = crate::XtreamGuideMovies::for_replay_listing(
                app,
                playlists,
                target,
                user,
                channels,
                scope.replay_windows,
                now,
            )
            .await;
            #[cfg(feature = "test-support")]
            ReplayListingStage::ResolvedReplay.pause(attempt).await;
            // Never open the guide while holding the final disk Live guard.
            let replay = read.checked(app).await;
            let rows = match ready {
                Some(memory) => memory,
                None => open().await?,
            };
            if let Some(replay) = replay.filter(|_| publication.is_current()) {
                return Ok((rows, replay));
            }
            log::debug!("Guide for {} changed during Live listing (attempt {attempt})", target.name);
            if attempt == 2 {
                return Ok((rows, ReplayAvailability::configured(channels)));
            }
            attempt += 1;
        }
    }

    async fn with_filter(
        app_config: &AppConfig,
        playlists: &PlaylistStorageState,
        target: &ConfigTarget,
        item_filter: Arc<XtreamItemFilter>,
    ) -> Result<Self, TuliproxError> {
        let cluster = item_filter.cluster;

        if target.use_memory_cache {
            let memory_items = {
                let data = playlists.data.read().await;
                data.get(&target.name).and_then(|storage| storage.xtream.as_ref()).map(|xtream_storage| {
                    let (tree, order) = xtream_storage.get_cluster(cluster);
                    let mut matching = Vec::new();
                    for (_, key) in order {
                        if let Some(item) = tree.query(key) {
                            if item_filter.matches(item) {
                                matching.push(item.clone());
                            }
                        }
                    }
                    matching
                })
            };

            if let Some(items) = memory_items {
                return Ok(Self { inner: XtreamPlaylistIteratorInner::Memory(items.into_iter()) });
            }
        }
        Self::from_disk(app_config, target, item_filter, None).await
    }

    /// `lock` is a read lock of the list the caller already holds.
    async fn from_disk(
        app_config: &AppConfig,
        target: &ConfigTarget,
        item_filter: Arc<XtreamItemFilter>,
        lock: Option<FileReadGuard>,
    ) -> Result<Self, TuliproxError> {
        let cluster = item_filter.cluster;
        let config = app_config.config.load();
        if let Some(storage_path) = xtream_get_storage_path(&config, target.name.as_str()) {
            let xtream_path = xtream_get_file_path(&storage_path, cluster);
            // One read lock, shared by the stream (LockedReceiverStream) and the background reader.
            // A second read lock on the same path would deadlock behind a queued writer.
            let file_lock = Arc::new(match lock {
                Some(lock) => lock,
                None => app_config.file_locks.read_lock(&xtream_path).await,
            });
            if !xtream_path.exists() {
                return Err(TuliproxError::Config(format!("No {cluster} entries found for target {}", target.name)));
            }
            let bg_lock = Arc::clone(&file_lock);

            let xtream_path = xtream_path.clone();
            let index_path = get_file_path_for_db_index(&xtream_path);
            let (tx, rx) = mpsc::channel::<Result<(XtreamPlaylistItem, bool), TuliproxError>>(256);

            let xtream_path_for_log = xtream_path.clone();
            let join_error_tx = tx.clone();
            let handle = task::spawn_blocking(move || {
                let _guard = bg_lock;
                stream_playlist_entries(&xtream_path, &index_path, cluster, &item_filter, &tx);
            });
            tokio::spawn(async move {
                if let Err(err) = handle.await {
                    error!(
                        "Xtream playlist iterator task failed for {} (cluster {cluster}): {err}",
                        xtream_path_for_log.display()
                    );
                    let _ = join_error_tx
                        .send(Err(TuliproxError::RepositoryXtream(format!(
                            "Xtream playlist iterator task failed for {}: {err}",
                            xtream_path_for_log.display()
                        ))))
                        .await;
                }
            });

            Ok(Self { inner: XtreamPlaylistIteratorInner::Disk(LockedReceiverStream::new_shared(rx, file_lock)) })
        } else {
            Err(TuliproxError::Config(format!("Failed to find xtream storage for target {}", target.name)))
        }
    }

    /// Collect guide keys from this filtered listing. Keep a ready memory listing, but drain
    /// and drop the disk reader before the caller looks up replay.
    pub(crate) async fn into_guide_scope(
        mut self,
        metadata: Option<&MovieGuideChannels<'_>>,
        replay: Option<&VodCatchupChannels<'_>>,
    ) -> (Option<Self>, LiveGuideScope) {
        let mut scope = LiveGuideScope::default();
        let mut collect = |item: &XtreamPlaylistItem| {
            let Some(id) = &item.epg_channel_id else { return };
            if let Some(key) = metadata.and_then(|m| m.metadata_key_for_playlist_id(id)) {
                scope.metadata_ids.insert(key);
            }
            if let Some((key, days)) = replay.and_then(|r| r.window_for_playlist_id(id)) {
                // A switched-off channel exposes no replay, but its broadcast and
                // editorial guide metadata above stays. Streams sharing one guide
                // ID keep the longest window; each stream still checks its own
                // limit when it is played.
                let switched_off = matches!(
                    &item.additional_properties,
                    Some(StreamProperties::Live(live)) if live.is_catchup_switched_off()
                );
                if !switched_off {
                    let days = match &item.additional_properties {
                        Some(StreamProperties::Live(live)) => live.effective_replay_days(days.get()),
                        _ => days.get(),
                    };
                    if let Some(days) = std::num::NonZeroU16::new(days) {
                        let entry = scope.replay_windows.entry(Arc::from(key)).or_insert(days);
                        if days > *entry {
                            *entry = days;
                        }
                    }
                }
            }
        };
        if let XtreamPlaylistIteratorInner::Memory(items) = &self.inner {
            items.as_slice().iter().for_each(collect);
            return (Some(self), scope);
        }
        while let Some(entry) = self.next().await {
            let Ok((item, _)) = entry else {
                // Wait for the producer to release its guard; neither selection is complete.
                while self.next().await.is_some() {}
                return (None, LiveGuideScope::default());
            };
            collect(&item);
        }
        (None, scope)
    }
}

/// Intersect the provider category IDs with the same item filter as `get_*_streams`.
/// The caller holds the category-view lock: read the streams from the same disk generation
/// as the category file, not the memory cache (an ordinary refresh reloads it afterwards).
/// Stop once every requested category has a representative; `None` means there is no published cluster file.
pub async fn xtream_visible_category_ids<S: std::hash::BuildHasher>(
    app: &AppConfig,
    target: &ConfigTarget,
    cluster: XtreamCluster,
    user: &ProxyUserCredentials,
    mut pending: HashSet<u32, S>,
) -> Option<HashSet<u32>> {
    let mut visible = HashSet::new();
    if pending.is_empty() {
        return Some(visible);
    }
    let Some(filter) = XtreamItemFilter::new(app, target, cluster, None, user).await else { return Some(visible) };
    let mut items = crate::iter_raw_xtream_target_playlist(app, target, cluster).await?;
    while let Some(Ok(item)) = items.next().await {
        if pending.contains(&item.category_id) && filter.matches(&item) {
            visible.insert(item.category_id);
            pending.remove(&item.category_id);
            if pending.is_empty() {
                break;
            }
        }
    }
    Some(visible)
}

/// Single item lookup of one user's Xtream output.
///
/// The `HDHomeRun` tuner endpoints resolve the guide numbers they find in the target guide index
/// with this instead of walking the playlists. It answers with the same item the iterators publish,
/// and the bouquet and content filter of every cluster are prepared once for all the candidates of
/// one request.
pub struct XtreamUserItemLookup<'a> {
    app_config: &'a Arc<AppConfig>,
    playlists: &'a PlaylistStorageState,
    target: &'a ConfigTarget,
    /// Filters of the requested clusters this user may watch.
    filters: Vec<Arc<XtreamItemFilter>>,
}

impl<'a> XtreamUserItemLookup<'a> {
    pub async fn new(
        app_config: &'a Arc<AppConfig>,
        playlists: &'a PlaylistStorageState,
        target: &'a ConfigTarget,
        user: &ProxyUserCredentials,
        clusters: &[XtreamCluster],
    ) -> Self {
        let mut filters = Vec::with_capacity(clusters.len());
        for &cluster in clusters {
            if let Some(filter) = XtreamItemFilter::new(app_config, target, cluster, None, user).await {
                filters.push(Arc::new(filter));
            }
        }
        Self { app_config, playlists, target, filters }
    }

    /// The item the output publishes for `stream_id` in `cluster`, or `None` when the cluster is
    /// not served to this user, the playlist does not hold the id, or this user's filters exclude it.
    pub async fn get(&self, stream_id: u32, cluster: XtreamCluster) -> Option<XtreamPlaylistItem> {
        let filter = self.filters.iter().find(|filter| filter.cluster == cluster)?;
        match xtream_get_item_for_stream_id(stream_id, self.app_config, self.playlists, self.target, Some(cluster))
            .await
        {
            Ok(item) => filter.matches(&item).then_some(item),
            Err(err) => {
                log::debug!("No xtream playlist item {stream_id} in {cluster} for target {}: {err}", self.target.name);
                None
            }
        }
    }

    /// Resolve every distinct guide link against the same filtered batch. The caller chooses which
    /// facts to keep: replay listings need only the VID, XMLTV can keep editorial facts as well.
    pub(crate) async fn visible_movies<'link, T>(
        &self,
        links: impl IntoIterator<Item = &'link MovieLink> + Send,
        mut keep: impl FnMut(&MovieLink, &XtreamPlaylistItem) -> T,
    ) -> HashMap<MovieLink, T> {
        let links: HashSet<_> = links.into_iter().collect();
        let ids = links.iter().flat_map(|link| link.editions.as_slice()).map(|vid| vid.get()).collect();
        let items = self.resolve_video_items(ids).await;
        links
            .into_iter()
            .filter_map(|link| {
                let item = Self::matching_movie_edition(&items, link)?;
                Some((link.clone(), keep(link, item)))
            })
            .collect()
    }

    /// Batch-resolve visible VOD items directly from memory or a single Video B+Tree reader
    /// without falling back to the target ID-mapping database for missing IDs.
    async fn resolve_video_items(&self, mut candidate_ids: Vec<u32>) -> HashMap<u32, XtreamPlaylistItem> {
        let Some(filter) = self.filters.iter().find(|filter| filter.cluster == XtreamCluster::Video).cloned() else {
            return HashMap::new();
        };
        candidate_ids.sort_unstable();
        candidate_ids.dedup();
        if candidate_ids.is_empty() {
            return HashMap::new();
        }

        if self.target.use_memory_cache {
            let data = self.playlists.data.read().await;
            if let Some(xtream_storage) = data.get(&self.target.name).and_then(|storage| storage.xtream.as_ref()) {
                if !xtream_storage.vod.is_empty() {
                    #[cfg(feature = "test-support")]
                    if let Some(reads) = self.playlists.video_batch_reads.get() {
                        let _ = reads.send((crate::VideoBatchBackend::Memory, candidate_ids.clone()));
                    }
                    let mut resolved = HashMap::new();
                    for vid in candidate_ids {
                        if let Some(item) = xtream_storage.vod.query(&vid) {
                            if item.item_type.is_video() && filter.matches(item) {
                                resolved.insert(vid, item.clone());
                            }
                        }
                    }
                    return resolved;
                }
            }
        }

        let Some(storage_path) = xtream_get_storage_path(&self.app_config.config.load(), &self.target.name) else {
            return HashMap::new();
        };
        let video_path = xtream_get_file_path(&storage_path, XtreamCluster::Video);
        let file_lock = self.app_config.file_locks.read_lock(&video_path).await;
        let target_name = self.target.name.clone();
        #[cfg(feature = "test-support")]
        let batch_reads = self.playlists.video_batch_reads.get().cloned();
        match task::spawn_blocking(move || {
            let _guard = file_lock;
            let mut query = match BPlusTreeQuery::<u32, XtreamPlaylistItem>::try_new(&video_path) {
                Ok(query) => query,
                Err(err) => {
                    log::debug!("No video playlist DB {} for target {target_name}: {err}", video_path.display());
                    return HashMap::new();
                }
            };
            #[cfg(feature = "test-support")]
            if let Some(reads) = batch_reads {
                let _ = reads.send((crate::VideoBatchBackend::Disk, candidate_ids.clone()));
            }
            let mut resolved = HashMap::new();
            for vid in candidate_ids {
                match query.query_zero_copy(&vid) {
                    Ok(Some(item)) if item.item_type.is_video() && filter.matches(&item) => {
                        resolved.insert(vid, item);
                    }
                    Ok(_) => {}
                    Err(err) => {
                        log::debug!("Video lookup failed for id {vid} in target {target_name}: {err}");
                    }
                }
            }
            resolved
        })
        .await
        {
            Ok(resolved) => resolved,
            Err(err) => {
                log::debug!("Video batch lookup task failed for target {}: {err}", self.target.name);
                HashMap::new()
            }
        }
    }

    /// Preference follows the link's published order, not the order of the batch read.
    fn matching_movie_edition<'b>(
        items: &'b HashMap<u32, XtreamPlaylistItem>,
        link: &MovieLink,
    ) -> Option<&'b XtreamPlaylistItem> {
        link.editions
            .as_slice()
            .iter()
            .filter_map(|vid| items.get(&vid.get()))
            .find(|item| item.additional_properties.as_ref().and_then(StreamProperties::get_tmdb_id) == Some(link.tmdb))
    }
}

impl Stream for XtreamPlaylistIterator {
    type Item = Result<(XtreamPlaylistItem, bool), TuliproxError>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match &mut self.inner {
            XtreamPlaylistIteratorInner::Disk(stream) => Pin::new(stream).poll_next(cx),
            XtreamPlaylistIteratorInner::Memory(iter) => {
                let next_item = iter.next().map(|item| {
                    let has_next = !iter.as_slice().is_empty();
                    (item, has_next)
                });
                Poll::Ready(next_item.map(Ok))
            }
        }
    }
}

type XtreamJsonStream = Pin<Box<dyn Stream<Item = Result<(String, bool), TuliproxError>> + Send>>;

/// Serializes one playlist item into the JSON a `get_*_streams` response publishes.
///
/// Every streaming listing — the playlist iterator and synthetic entries such as
/// recordings — must produce byte-identical documents for the same item, so the
/// resource-host preparation and the error mapping live here once.
pub async fn xtream_item_json(
    item: &XtreamPlaylistItem,
    options: &XtreamMappingOptions,
) -> Result<String, TuliproxError> {
    xtream_item_json_with_archive(item, options, None).await
}

async fn xtream_item_json_with_archive(
    item: &XtreamPlaylistItem,
    options: &XtreamMappingOptions,
    archive_days: Option<u16>,
) -> Result<String, TuliproxError> {
    prepare_xtream_resource_hosts(item, options).await;
    let mut doc = item.to_document(options);
    // A channel whose catch-up was switched off keeps its zero archive flags,
    // even when an EPG replay window is configured for it.
    let switched_off =
        matches!(&item.additional_properties, Some(StreamProperties::Live(live)) if live.is_catchup_switched_off());
    let archive_days = archive_days.map(|days| match &item.additional_properties {
        Some(StreamProperties::Live(live)) => live.effective_replay_days(days),
        _ => days,
    });
    if let Some(days) = archive_days.filter(|_| !switched_off) {
        doc.set_live_archive_days(days);
    }
    serde_json::to_string(&doc).map_err(|error| TuliproxError::RepositoryXtream(error.to_string()))
}

pub struct XtreamPlaylistJsonIterator {
    inner: XtreamJsonStream,
}

impl XtreamPlaylistJsonIterator {
    /// The published list for a filter and options the caller has prepared. It skips the memory cache, which can
    /// be older than the files, and knows no replay flags.
    pub(crate) async fn from_disk(
        app_config: &AppConfig,
        target: &ConfigTarget,
        item_filter: Arc<XtreamItemFilter>,
        options: Arc<XtreamMappingOptions>,
        lock: FileReadGuard,
    ) -> Result<Self, TuliproxError> {
        let raw = XtreamPlaylistIterator::from_disk(app_config, target, item_filter, Some(lock)).await?;
        let inner = raw.then(move |entry| {
            let options = Arc::clone(&options);
            async move {
                let (item, has_next) = entry?;
                Ok((xtream_item_json(&item, &options).await?, has_next))
            }
        });
        Ok(Self { inner: Box::pin(inner) })
    }

    pub async fn new(
        cluster: XtreamCluster,
        app_config: &Arc<AppConfig>,
        playlists: &PlaylistStorageState,
        target: &ConfigTarget,
        category_id: Option<u32>,
        user: &ProxyUserCredentials,
    ) -> Result<Self, TuliproxError> {
        let xtream_output = target.get_xtream_output().ok_or_else(|| {
            TuliproxError::Config(format!("Unexpected: xtream output required for target {}", target.name))
        })?;
        if !user.allows_cluster(cluster) {
            return Ok(Self { inner: Box::pin(futures::stream::empty()) });
        }
        let encrypt_secret = app_config.get_encrypt_secret();
        let options = Arc::new(xtream_mapping_option_from_target_options(
            target,
            xtream_output,
            app_config,
            user,
            encrypt_secret,
        )?);
        let Some(item_filter) = XtreamItemFilter::new(app_config, target, cluster, category_id, user).await else {
            return Ok(Self { inner: Box::pin(futures::stream::empty()) });
        };
        let item_filter = Arc::new(item_filter);
        let channels = if cluster == XtreamCluster::Live { target.vod_catchup_channels() } else { None };
        let (raw, replay) = match channels {
            Some(channels) if user.allows_cluster(XtreamCluster::Video) => {
                XtreamPlaylistIterator::with_replay(app_config, playlists, target, user, &item_filter, &channels)
                    .await?
            }
            other => (
                XtreamPlaylistIterator::with_filter(app_config, playlists, target, item_filter).await?,
                other.as_ref().map(ReplayAvailability::configured).unwrap_or_default(),
            ),
        };
        let inner = raw.then(move |entry| {
            let options = Arc::clone(&options);
            let entry = entry.map(|(item, has_next)| {
                let days = item.epg_channel_id.as_deref().and_then(|id| replay.for_playlist_id(id));
                (item, has_next, days)
            });
            async move {
                let (item, has_next, days) = entry?;
                let json = xtream_item_json_with_archive(&item, &options, days).await?;
                Ok((json, has_next))
            }
        });
        Ok(Self { inner: Box::pin(inner) })
    }
}

impl Stream for XtreamPlaylistJsonIterator {
    type Item = Result<(String, bool), TuliproxError>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::{XtreamItemFilter, XtreamPlaylistIterator, XtreamPlaylistIteratorInner};
    use crate::{
        bplustree::BPlusTree,
        test_config::{app_config_in, target_with_output, xtream_playlist_item},
        xtream_get_file_path, xtream_get_storage_path, LockedReceiverStream, PlaylistStorageState,
    };
    use futures::{poll, StreamExt};
    use shared::{
        model::{ClusterFlags, PlaylistItemType, VirtualId, XtreamCluster, XtreamPlaylistItem},
        utils::Internable,
    };
    use std::time::Duration;
    use tokio::{sync::mpsc, time::timeout};
    use tuliprox_core::model::{ProxyUserCredentials, TargetOutput, XtreamTargetFlagsSet, XtreamTargetOutput};

    mod vod_catchup;

    #[test]
    fn cluster_guard_respects_user_cluster_flags() {
        let mut user = ProxyUserCredentials::default();
        user.output_clusters = ClusterFlags::Live | ClusterFlags::Series;

        assert!(user.allows_cluster(XtreamCluster::Live));
        assert!(!user.allows_cluster(XtreamCluster::Video));
        assert!(user.allows_cluster(XtreamCluster::Series));
    }

    #[test]
    fn matches_filters_applies_user_content_filter() {
        let make_item = |group: &str| XtreamPlaylistItem {
            virtual_id: VirtualId::new(1),
            provider_id: 1,
            name: "name".intern(),
            logo: "".intern(),
            logo_small: "".intern(),
            group: group.intern(),
            title: "title".intern(),
            parent_code: "".intern(),
            rec: "".intern(),
            url: "http://example.test/live.ts".intern(),
            epg_channel_id: None,
            xtream_cluster: XtreamCluster::Live,
            additional_properties: None,
            item_type: PlaylistItemType::Live,
            category_id: 1,
            input_name: "input".intern(),
            channel_no: 0,
            source_ordinal: 0,
            input_stream_id: "1".intern(),
            upstream_user_agent: None,
            input_url: "".intern(),
        };
        let filter = std::sync::Arc::new(
            shared::foundation::get_filter(r#"NOT Group ~ "^VIP.*""#, None).expect("filter parses"),
        );

        let without_filter = XtreamItemFilter {
            cluster: XtreamCluster::Live,
            category_id: None,
            bouquet_filter: None,
            vod_sources: None,
            user_filter: None,
        };
        let with_filter = XtreamItemFilter {
            cluster: XtreamCluster::Live,
            category_id: None,
            bouquet_filter: None,
            vod_sources: None,
            user_filter: Some(filter),
        };

        // no filter: everything passes
        assert!(without_filter.matches(&make_item("VIP Sports")));
        // filter hides matching groups, keeps the rest
        assert!(!with_filter.matches(&make_item("VIP Sports")));
        assert!(with_filter.matches(&make_item("News")));
    }

    #[tokio::test]
    async fn vod_catchup_skips_stale_and_filtered_editions_in_publication_order() {
        use super::XtreamUserItemLookup;
        use shared::{
            foundation::get_filter,
            model::{StreamProperties, VideoStreamProperties, VodMovieIds},
        };
        use std::sync::Arc;
        use tuliprox_core::model::{ConfigInput, ConfigSource, MovieLink, SourcesConfig};

        let dir = tempfile::tempdir().unwrap();
        let app = app_config_in(dir.path());
        let target = target_with_output(
            "replay",
            TargetOutput::Xtream(XtreamTargetOutput { flags: XtreamTargetFlagsSet::new(), trakt: None, filter: None }),
        );
        let input = Arc::new(ConfigInput { name: "input".intern(), enabled: true, ..Default::default() });
        app.sources.store(Arc::new(SourcesConfig {
            sources: vec![ConfigSource { inputs: vec![input.name.clone()], targets: vec![Arc::new(target.clone())] }],
            inputs: vec![input],
            ..Default::default()
        }));
        let storage = xtream_get_storage_path(&app.config.load(), &target.name).unwrap();
        std::fs::create_dir_all(&storage).unwrap();
        let mut tree = BPlusTree::new();
        for (vid, input, group, tmdb) in [
            (31, "retired", "Movies", 42),
            (7, "input", "Movies", 71),
            (20, "input", "Restricted", 42),
            (15, "input", "Movies", 42),
            (2, "input", "Movies", 42),
        ] {
            let mut item = xtream_playlist_item(vid);
            item.xtream_cluster = XtreamCluster::Video;
            item.item_type = PlaylistItemType::Video;
            item.input_name = input.intern();
            item.group = group.intern();
            item.additional_properties = Some(StreamProperties::Video(Box::new(VideoStreamProperties {
                tmdb: Some(tmdb),
                ..Default::default()
            })));
            tree.insert(vid, item);
        }
        tree.store(&xtream_get_file_path(&storage, XtreamCluster::Video)).unwrap();
        let mut user = ProxyUserCredentials::default();
        user.t_filter = Some(Arc::new(get_filter(r#"Group != "Restricted""#, None).unwrap()));
        let playlists = PlaylistStorageState::default();
        let lookup = XtreamUserItemLookup::new(&app, &playlists, &target, &user, &[XtreamCluster::Video]).await;
        let link = |ids: &[u32]| MovieLink {
            tmdb: 42,
            editions: VodMovieIds::Multiple(Arc::new(ids.iter().copied().map(VirtualId::new).collect())),
        };
        let preferred = link(&[31, 7, 20, 15, 2]);
        let repeat = link(&[31, 7, 20, 15, 2]);
        let reordered = link(&[31, 7, 20, 2, 15]);
        let mut projections = 0;
        let mut movies = lookup
            .visible_movies([&preferred, &repeat, &reordered], |_, item| {
                projections += 1;
                item.virtual_id
            })
            .await;
        assert_eq!(projections, 2, "project only distinct visible links");
        assert_eq!(movies.remove(&preferred), Some(VirtualId::new(15)));
        assert_eq!(movies.remove(&reordered), Some(VirtualId::new(2)));
        assert!(movies.is_empty(), "the batch returned an unrequested link");

        let unavailable = link(&[31, 7, 20]);
        let movies = lookup.visible_movies([&unavailable], |_, item| item.virtual_id).await;
        assert!(movies.is_empty(), "no fallback when every requested edition is stale or filtered");
    }

    #[tokio::test]
    async fn empty_iterator_yields_no_items() {
        let mut iter = XtreamPlaylistIterator::empty();
        assert!(iter.next().await.is_none());
    }

    #[tokio::test]
    async fn iterator_forwards_one_storage_error_then_ends() {
        let (tx, rx) = mpsc::channel(2);
        let item = XtreamPlaylistItem {
            virtual_id: VirtualId::new(1),
            provider_id: 1,
            name: "name".intern(),
            logo: "".intern(),
            logo_small: "".intern(),
            group: "group".intern(),
            title: "title".intern(),
            parent_code: "".intern(),
            rec: "".intern(),
            url: "http://example.test/live.ts".intern(),
            epg_channel_id: None,
            xtream_cluster: XtreamCluster::Live,
            additional_properties: None,
            item_type: PlaylistItemType::Live,
            category_id: 1,
            input_name: "input".intern(),
            channel_no: 0,
            source_ordinal: 0,
            input_stream_id: "1".intern(),
            upstream_user_agent: None,
            input_url: "".intern(),
        };
        assert!(tx.send(Ok((item, true))).await.is_ok());
        assert!(tx.send(Err(shared::error::TuliproxError::RepositoryXtream("corrupt page"))).await.is_ok());
        drop(tx);

        let mut iterator =
            XtreamPlaylistIterator { inner: XtreamPlaylistIteratorInner::Disk(LockedReceiverStream::new_empty(rx)) };
        assert!(iterator.next().await.is_some_and(|entry| entry.is_ok()));
        assert!(iterator.next().await.is_some_and(|entry| entry.is_err()));
        assert!(iterator.next().await.is_none());
    }

    #[tokio::test]
    async fn terminal_live_error_discards_both_movie_guide_selections() {
        let mut target = target_with_output("movies", TargetOutput::Xtream(XtreamTargetOutput::default()));
        let options = &mut target.options.get_or_insert_with(Default::default).epg_output;
        options.catalog_movie_metadata = ["Cinema"].into();
        let days = 7u16.try_into().unwrap();
        options.vod_catchup.insert("Cinema".into(), days);
        let metadata = target.movie_guide_channels().unwrap();
        let replay = target.vod_catchup_channels().unwrap();
        for fail in [false, true] {
            let (tx, rx) = mpsc::channel(2);
            let mut item = xtream_playlist_item(1);
            item.epg_channel_id = Some("Cinema".intern());
            tx.send(Ok((item, fail))).await.unwrap();
            if fail {
                tx.send(Err(shared::error::TuliproxError::RepositoryXtream("reader failed"))).await.unwrap();
            }
            drop(tx);
            let live = XtreamPlaylistIterator {
                inner: XtreamPlaylistIteratorInner::Disk(LockedReceiverStream::new_empty(rx)),
            };
            let (_, scope) = live.into_guide_scope(Some(&metadata), Some(&replay)).await;
            if fail {
                assert!(scope.metadata_ids.is_empty());
                assert!(scope.replay_windows.is_empty());
            } else {
                assert_eq!(scope.metadata_ids, ["Cinema".intern()].into());
                assert_eq!(scope.replay_windows, [("Cinema".intern(), days)].into());
            }
        }
    }

    #[tokio::test]
    async fn guide_scope_suppresses_replay_for_switched_off_channel_but_keeps_metadata() {
        use shared::model::{LiveStreamProperties, StreamProperties};

        let mut target = target_with_output("movies", TargetOutput::Xtream(XtreamTargetOutput::default()));
        let options = &mut target.options.get_or_insert_with(Default::default).epg_output;
        options.catalog_movie_metadata = ["Cinema"].into();
        let days = 7u16.try_into().unwrap();
        options.vod_catchup.insert("Cinema".into(), days);
        let metadata = target.movie_guide_channels().unwrap();
        let replay = target.vod_catchup_channels().unwrap();

        let mut item = xtream_playlist_item(1);
        item.epg_channel_id = Some("Cinema".intern());
        item.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
            catchup_disabled: true,
            ..LiveStreamProperties::default()
        })));
        let live = XtreamPlaylistIterator { inner: XtreamPlaylistIteratorInner::Memory(vec![item].into_iter()) };
        let (_, scope) = live.into_guide_scope(Some(&metadata), Some(&replay)).await;
        assert_eq!(scope.metadata_ids, ["Cinema".intern()].into());
        assert_eq!(scope.replay_windows, std::collections::BTreeMap::new());
    }

    #[tokio::test]
    async fn guide_scope_keeps_the_longest_replay_window_for_a_shared_epg_id() {
        use shared::model::{LiveStreamProperties, StreamProperties};

        let mut target = target_with_output("movies", TargetOutput::Xtream(XtreamTargetOutput::default()));
        let options = &mut target.options.get_or_insert_with(Default::default).epg_output;
        options.catalog_movie_metadata = ["Cinema"].into();
        let days = 7u16.try_into().unwrap();
        options.vod_catchup.insert("Cinema".into(), days);
        let metadata = target.movie_guide_channels().unwrap();
        let replay = target.vod_catchup_channels().unwrap();

        let make = |vid, limit| {
            let mut item = xtream_playlist_item(vid);
            item.epg_channel_id = Some("Cinema".intern());
            item.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
                catchup_limit: limit,
                ..LiveStreamProperties::default()
            })));
            item
        };
        for limited_first in [false, true] {
            let items = if limited_first {
                vec![make(1, Some(1)), make(2, None)]
            } else {
                vec![make(1, None), make(2, Some(1))]
            };
            let live = XtreamPlaylistIterator { inner: XtreamPlaylistIteratorInner::Memory(items.into_iter()) };
            let (_, scope) = live.into_guide_scope(Some(&metadata), Some(&replay)).await;
            assert_eq!(scope.replay_windows, [("Cinema".intern(), days)].into(), "limited_first={limited_first}");
        }
    }

    /// The iterator holds one read lock shared by its stream and its producer. The
    /// old shape took two on the same path, which deadlocked behind a queued writer.
    #[tokio::test]
    async fn iterator_holds_one_shared_read_lock_until_it_is_dropped() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let app_config = app_config_in(temp.path());
        let target = target_with_output(
            "lock-target",
            TargetOutput::Xtream(XtreamTargetOutput { flags: XtreamTargetFlagsSet::new(), trakt: None, filter: None }),
        );
        let storage_path = xtream_get_storage_path(&app_config.config.load(), &target.name).expect("storage path");
        let xtream_path = xtream_get_file_path(&storage_path, XtreamCluster::Live);
        std::fs::create_dir_all(xtream_path.parent().expect("parent dir")).expect("storage dir should be created");
        // More entries than the channel depth: the producer is still active while nothing is consumed.
        let mut tree = BPlusTree::new();
        for id in 1..=400u32 {
            tree.insert(id, xtream_playlist_item(id));
        }
        tree.store(&xtream_path).expect("xtream playlist should persist");

        let mut iterator = XtreamPlaylistIterator::new(
            XtreamCluster::Live,
            &app_config,
            &PlaylistStorageState::default(),
            &target,
            None,
            &ProxyUserCredentials::default(),
        )
        .await
        .expect("iterator should open");
        assert!(iterator.next().await.is_some_and(|entry| entry.is_ok()));

        let mut write = Box::pin(app_config.file_locks.write_lock(&xtream_path));
        assert!(poll!(&mut write).is_pending(), "writer must wait while the iterator is alive");

        drop(iterator);
        let guard = timeout(Duration::from_secs(5), write)
            .await
            .expect("queued writer must complete once iterator and producer are gone");
        drop(guard);
        assert!(app_config.file_locks.try_write_lock(&xtream_path).await.is_ok(), "no read guard may be left behind");
    }

    fn sample_series_item_with_details(id: u32) -> XtreamPlaylistItem {
        use shared::model::{
            SeriesStreamDetailEpisodeProperties, SeriesStreamDetailProperties, SeriesStreamDetailSeasonProperties,
            SeriesStreamProperties, StreamProperties,
        };

        let details = SeriesStreamDetailProperties {
            year: Some(2024),
            seasons: Some(vec![SeriesStreamDetailSeasonProperties {
                name: "Season 1".intern(),
                season_number: 1,
                episode_count: 5,
                overview: Some("Overview".intern()),
                air_date: Some("2024-01-01".intern()),
                cover: Some("http://example.test/s1.jpg".intern()),
                cover_tmdb: None,
                cover_big: None,
                duration: None,
            }]),
            episodes: Some(vec![SeriesStreamDetailEpisodeProperties {
                id: 501,
                episode_num: 1,
                season: 1,
                title: "Episode 1".intern(),
                container_extension: "mp4".intern(),
                custom_sid: None,
                added: "1700000000".intern(),
                direct_source: "".intern(),
                tmdb: Some(999),
                release_date: "2024-01-01".intern(),
                series_release_date: None,
                plot: Some("Plot".intern()),
                crew: None,
                duration_secs: 3600,
                duration: "60".intern(),
                movie_image: "http://example.test/e1.jpg".intern(),
                bitrate: 4500,
                rating: Some(8.0),
                video: None,
                audio: None,
            }]),
        };
        let series_props = SeriesStreamProperties {
            name: "Test Series".intern(),
            category_id: 1,
            series_id: id,
            cast: "Star".intern(),
            genre: Some("Sci-Fi".intern()),
            details: Some(details),
            ..Default::default()
        };
        XtreamPlaylistItem {
            virtual_id: VirtualId::new(id),
            provider_id: id,
            name: "Test Series".intern(),
            logo: "http://example.test/logo.png".intern(),
            logo_small: "".intern(),
            group: "Sci-Fi".intern(),
            title: "Test Series".intern(),
            parent_code: "".intern(),
            rec: "".intern(),
            url: format!("http://example.test/series/{id}").intern(),
            epg_channel_id: None,
            xtream_cluster: XtreamCluster::Series,
            additional_properties: Some(StreamProperties::Series(Box::new(series_props))),
            item_type: PlaylistItemType::SeriesInfo,
            category_id: 1,
            input_name: "test-input".intern(),
            channel_no: 10,
            source_ordinal: 0,
            input_stream_id: id.to_string().intern(),
            upstream_user_agent: None,
            input_url: "".intern(),
        }
    }

    #[tokio::test]
    async fn series_iterator_skips_episode_details() {
        use shared::model::StreamProperties;

        let temp = tempfile::tempdir().expect("temp dir should be created");
        let app_config = app_config_in(temp.path());
        let target = target_with_output(
            "series-target",
            TargetOutput::Xtream(XtreamTargetOutput { flags: XtreamTargetFlagsSet::new(), trakt: None, filter: None }),
        );
        let storage_path = xtream_get_storage_path(&app_config.config.load(), &target.name).expect("storage path");
        let xtream_path = xtream_get_file_path(&storage_path, XtreamCluster::Series);
        std::fs::create_dir_all(xtream_path.parent().expect("parent dir")).expect("storage dir should be created");

        let mut tree = BPlusTree::new();
        tree.insert(77u32, sample_series_item_with_details(77));
        tree.store(&xtream_path).expect("series playlist should persist");

        let mut iterator = XtreamPlaylistIterator::new(
            XtreamCluster::Series,
            &app_config,
            &PlaylistStorageState::default(),
            &target,
            None,
            &ProxyUserCredentials::default(),
        )
        .await
        .expect("iterator should open");

        let entry = iterator.next().await.expect("entry should be yielded").expect("entry is ok");
        let (item, has_next) = entry;
        assert!(!has_next);

        // Header fields intact
        assert_eq!(item.virtual_id, VirtualId::new(77));
        assert_eq!(item.provider_id, 77);
        assert_eq!(item.name.as_ref(), "Test Series");
        assert_eq!(item.category_id, 1);
        assert_eq!(item.item_type, PlaylistItemType::SeriesInfo);

        // Details skipped
        match item.additional_properties {
            Some(StreamProperties::Series(series)) => {
                assert_eq!(series.name.as_ref(), "Test Series");
                assert_eq!(series.series_id, 77);
                assert_eq!(series.genre.as_deref(), Some("Sci-Fi"));
                assert_eq!(series.details, None, "details must be None on the list iterator");
            }
            other => panic!("expected Series properties, got {other:?}"),
        }

        assert!(iterator.next().await.is_none());
    }

    #[tokio::test]
    async fn memory_path_yields_same_items_and_order_as_disk_path_with_sorted_index() {
        use crate::{load_xtream_target_storage, PlaylistStorage};

        let temp = tempfile::tempdir().expect("temp dir should be created");
        let app_config = app_config_in(temp.path());
        let mut target = target_with_output(
            "sorted-test-target",
            TargetOutput::Xtream(XtreamTargetOutput { flags: XtreamTargetFlagsSet::new(), trakt: None, filter: None }),
        );
        let storage_path = xtream_get_storage_path(&app_config.config.load(), &target.name).expect("storage path");
        let xtream_path = xtream_get_file_path(&storage_path, XtreamCluster::Live);
        std::fs::create_dir_all(xtream_path.parent().expect("parent dir")).expect("storage dir should be created");

        let mut item1 = xtream_playlist_item(1);
        item1.source_ordinal = 300;
        let mut item2 = xtream_playlist_item(2);
        item2.source_ordinal = 100;
        let mut item3 = xtream_playlist_item(3);
        item3.source_ordinal = 200;

        let mut tree = BPlusTree::new();
        tree.insert(1u32, item1);
        tree.insert(2u32, item2);
        tree.insert(3u32, item3);
        tree.store_with_index(&xtream_path, |pli| pli.source_ordinal).expect("store_with_index succeeds");

        let storage = load_xtream_target_storage(&app_config, &target).await.expect("load storage");
        assert_eq!(storage.live_order, vec![(100, 2), (200, 3), (300, 1)]);

        let playlists = PlaylistStorageState::new();
        playlists.cache_playlist(&target.name, PlaylistStorage::XtreamPlaylist(Box::new(storage))).await;

        // 1. Read via disk path (use_memory_cache: false)
        target.use_memory_cache = false;
        let disk_iter = XtreamPlaylistIterator::new(
            XtreamCluster::Live,
            &app_config,
            &playlists,
            &target,
            None,
            &ProxyUserCredentials::default(),
        )
        .await
        .expect("disk iterator opens");
        let disk_items: Vec<(XtreamPlaylistItem, bool)> =
            disk_iter.collect::<Vec<_>>().await.into_iter().map(Result::unwrap).collect();

        // 2. Read via memory path (use_memory_cache: true)
        target.use_memory_cache = true;
        let mem_iter = XtreamPlaylistIterator::new(
            XtreamCluster::Live,
            &app_config,
            &playlists,
            &target,
            None,
            &ProxyUserCredentials::default(),
        )
        .await
        .expect("memory iterator opens");
        let mem_items: Vec<(XtreamPlaylistItem, bool)> =
            mem_iter.collect::<Vec<_>>().await.into_iter().map(Result::unwrap).collect();

        assert_eq!(disk_items.len(), 3);
        assert_eq!(mem_items.len(), 3);
        assert_eq!(
            disk_items
                .iter()
                .map(|(item, has_next)| (item.virtual_id.get(), item.name.as_ref(), *has_next))
                .collect::<Vec<_>>(),
            mem_items
                .iter()
                .map(|(item, has_next)| (item.virtual_id.get(), item.name.as_ref(), *has_next))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            mem_items.iter().map(|(item, has_next)| (item.virtual_id.get(), *has_next)).collect::<Vec<_>>(),
            vec![(2, true), (3, true), (1, false)]
        );
    }

    fn live_group(id: u32, name: &str) -> shared::model::PlaylistGroup {
        use shared::model::{PlaylistGroup, PlaylistItem, PlaylistItemHeader};
        let group_name = name.intern();
        let mut header = PlaylistItemHeader {
            id: id.to_string().intern(),
            name: format!("Channel {name}").intern(),
            title: format!("Channel {name}").intern(),
            group: group_name.clone(),
            item_type: PlaylistItemType::Live,
            xtream_cluster: XtreamCluster::Live,
            url: format!("http://example.test/live/{id}").intern(),
            ..Default::default()
        };
        header.gen_uuid();
        PlaylistGroup {
            id,
            title: group_name,
            channels: vec![PlaylistItem { header }],
            xtream_cluster: XtreamCluster::Live,
        }
    }

    #[tokio::test]
    async fn xtream_bouquet_survives_category_absence_and_id_change() {
        use crate::{
            persist_playlist, save_user_bouquet,
            test_config::{app_config_from, empty_paths},
            xtream_get_playlist_categories, TargetPlaylistPersistOptions, XtreamUserItemLookup,
        };
        use shared::model::{PlaylistBouquetDto, PlaylistClusterBouquetDto};
        use tuliprox_core::model::Config;

        let temp = tempfile::tempdir().expect("temp dir should be created");
        let config = Config {
            storage_dir: temp.path().join("storage").to_string_lossy().into_owned(),
            user_config_dir: Some(temp.path().join("users").to_string_lossy().into_owned()),
            ..Config::default()
        };
        let app_config = std::sync::Arc::new(app_config_from(config, empty_paths(), None));
        let target = target_with_output(
            "bouquet-target",
            TargetOutput::Xtream(XtreamTargetOutput { flags: XtreamTargetFlagsSet::new(), trakt: None, filter: None }),
        );

        persist_playlist(
            &app_config,
            &mut [live_group(1, "A"), live_group(2, "B")],
            None,
            &target,
            None,
            TargetPlaylistPersistOptions::default(),
        )
        .await
        .expect("initial publish should succeed");

        let initial_cats = xtream_get_playlist_categories(&app_config, &target.name, XtreamCluster::Live)
            .await
            .expect("initial categories should exist");
        let initial_a_id = initial_cats.iter().find(|c| c.name == "A").expect("category A").id;

        let bouquet = PlaylistBouquetDto {
            xtream: Some(PlaylistClusterBouquetDto { live: Some(vec!["A".to_string()]), ..Default::default() }),
            m3u: None,
            ..Default::default()
        };
        save_user_bouquet(&app_config, &target.name, "alice", &bouquet).await.expect("save bouquet");

        // Publish without A, then publish with A again so A gets a new category_id.
        persist_playlist(
            &app_config,
            &mut [live_group(2, "B")],
            None,
            &target,
            None,
            TargetPlaylistPersistOptions::default(),
        )
        .await
        .expect("publish without A should succeed");

        persist_playlist(
            &app_config,
            &mut [live_group(1, "A"), live_group(2, "B")],
            None,
            &target,
            None,
            TargetPlaylistPersistOptions::default(),
        )
        .await
        .expect("republish with A should succeed");

        let republished_cats = xtream_get_playlist_categories(&app_config, &target.name, XtreamCluster::Live)
            .await
            .expect("republished categories should exist");
        let new_a_id = republished_cats.iter().find(|c| c.name == "A").expect("category A").id;
        let b_id = republished_cats.iter().find(|c| c.name == "B").expect("category B").id;
        assert_ne!(new_a_id, initial_a_id, "category A must receive a new id after temporary absence");

        let mut user = ProxyUserCredentials::default();
        user.username = "alice".to_string();
        user.output_clusters = ClusterFlags::all();
        let playlists = PlaylistStorageState::default();

        let iter = XtreamPlaylistIterator::new(XtreamCluster::Live, &app_config, &playlists, &target, None, &user)
            .await
            .expect("iterator should open");
        let items: Vec<XtreamPlaylistItem> =
            iter.collect::<Vec<_>>().await.into_iter().map(|entry| entry.expect("ok").0).collect();
        let groups: Vec<&str> = items.iter().map(|item| item.group.as_ref()).collect();
        assert_eq!(groups, vec!["A"]);

        let lookup = XtreamUserItemLookup::new(&app_config, &playlists, &target, &user, &[XtreamCluster::Live]).await;
        assert!(lookup.get(items[0].virtual_id.get(), XtreamCluster::Live).await.is_some());

        let foreign_iter =
            XtreamPlaylistIterator::new(XtreamCluster::Live, &app_config, &playlists, &target, Some(b_id), &user)
                .await
                .expect("iterator for foreign category should open");
        let foreign_items: Vec<XtreamPlaylistItem> =
            foreign_iter.collect::<Vec<_>>().await.into_iter().map(|entry| entry.expect("ok").0).collect();
        assert!(foreign_items.is_empty(), "category outside bouquet must yield no items");

        let allowed_iter =
            XtreamPlaylistIterator::new(XtreamCluster::Live, &app_config, &playlists, &target, Some(new_a_id), &user)
                .await
                .expect("iterator for allowed category should open");
        let allowed_groups: Vec<String> = allowed_iter
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .map(|entry| entry.expect("ok").0.group.to_string())
            .collect();
        assert_eq!(allowed_groups, vec!["A"]);
    }

    #[tokio::test]
    async fn xtream_request_category_id_outside_bouquet_yields_no_items() {
        use crate::{
            persist_playlist, save_user_bouquet,
            test_config::{app_config_from, empty_paths},
            xtream_get_playlist_categories, TargetPlaylistPersistOptions,
        };
        use shared::model::{PlaylistBouquetDto, PlaylistClusterBouquetDto};
        use tuliprox_core::model::Config;

        let temp = tempfile::tempdir().expect("temp dir should be created");
        let config = Config {
            storage_dir: temp.path().join("storage").to_string_lossy().into_owned(),
            user_config_dir: Some(temp.path().join("users").to_string_lossy().into_owned()),
            ..Config::default()
        };
        let app_config = std::sync::Arc::new(app_config_from(config, empty_paths(), None));
        let target = target_with_output(
            "bouquet-and-target",
            TargetOutput::Xtream(XtreamTargetOutput { flags: XtreamTargetFlagsSet::new(), trakt: None, filter: None }),
        );

        persist_playlist(
            &app_config,
            &mut [live_group(1, "A"), live_group(2, "B")],
            None,
            &target,
            None,
            TargetPlaylistPersistOptions::default(),
        )
        .await
        .expect("publish should succeed");

        let cats = xtream_get_playlist_categories(&app_config, &target.name, XtreamCluster::Live)
            .await
            .expect("categories should exist");
        let a_id = cats.iter().find(|c| c.name == "A").expect("category A").id;
        let b_id = cats.iter().find(|c| c.name == "B").expect("category B").id;

        let bouquet = PlaylistBouquetDto {
            xtream: Some(PlaylistClusterBouquetDto { live: Some(vec!["A".to_string()]), ..Default::default() }),
            m3u: None,
            ..Default::default()
        };
        save_user_bouquet(&app_config, &target.name, "alice", &bouquet).await.expect("save bouquet");

        let mut user = ProxyUserCredentials::default();
        user.username = "alice".to_string();
        user.output_clusters = ClusterFlags::all();
        let playlists = PlaylistStorageState::default();

        // Requesting B's category_id explicitly must still be denied by the bouquet.
        let b_iter =
            XtreamPlaylistIterator::new(XtreamCluster::Live, &app_config, &playlists, &target, Some(b_id), &user)
                .await
                .expect("iterator should open");
        let b_items: Vec<XtreamPlaylistItem> =
            b_iter.collect::<Vec<_>>().await.into_iter().map(|entry| entry.expect("ok").0).collect();
        assert!(b_items.is_empty(), "category_id outside bouquet must yield no items");

        // Requesting A's category_id succeeds, and category_id=0 keeps the bouquet filter.
        for cid in [Some(a_id), Some(0)] {
            let iter = XtreamPlaylistIterator::new(XtreamCluster::Live, &app_config, &playlists, &target, cid, &user)
                .await
                .expect("iterator should open");
            let groups: Vec<String> = iter
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .map(|entry| entry.expect("ok").0.group.to_string())
                .collect();
            assert_eq!(groups, vec!["A"]);
        }
    }
}
