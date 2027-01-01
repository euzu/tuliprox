use crate::{
    bplustree::BPlusTreeQuery, ensure_target_storage_path, get_file_path_for_db_index, load_user_category_order,
    m3u_get_file_path_for_db, m3u_get_item_for_stream_id, open_playlist_reader, storage_const, user_get_bouquet_filter,
    LockedReceiverStream, PlaylistStorageState, UserBouquetFilter,
};
use futures::{Stream, StreamExt};
use log::error;
use shared::{
    create_bitset,
    error::TuliproxError,
    model::{
        ClusterFlags, ConfigTargetOptions, M3uPlaylistItem, PlaylistItemType, ProxyType, ResourceOutputPolicy,
        StreamProperties, TargetType, UserCategoryOrder, XtreamCluster,
    },
    utils::{concat_path, extract_extension_from_url, sanitize_sensitive_info, Internable, PROVIDER_SCHEME_PREFIX},
};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::Path,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::{sync::mpsc, task};
use tuliprox_core::{
    model::{AppConfig, ConfigTarget, ProxyUserCredentials},
    utils::classify_output_resource_url,
};
use tuliprox_parser::m3u_format::{build_m3u_catchup_rewrite, flussonic_proxy_live_file};

create_bitset!(u8, M3uPlaylistIteratorFlags, MaskRedirectUrl, IncludeTypeInUrl, RewriteResource);

pub struct M3uPlaylistIterator {
    inner: LockedReceiverStream<Result<(M3uPlaylistItem, bool), TuliproxError>>,
}

struct UrlRewriteContext<'a> {
    base_url: &'a str,
    username: &'a str,
    password: &'a str,
}

fn build_rewritten_url(
    ctx: &UrlRewriteContext<'_>,
    source_url: &str,
    m3u_pli: &M3uPlaylistItem,
    typed: bool,
    prefix_path: &str,
    append_extension: bool,
) -> String {
    // Build URL efficiently with a single allocation using concat_string! macro
    let stream_type: &str = if typed {
        match m3u_pli.item_type {
            PlaylistItemType::Live
            | PlaylistItemType::Catchup
            | PlaylistItemType::LiveUnknown
            | PlaylistItemType::LiveHls
            | PlaylistItemType::LiveDash => "live",
            PlaylistItemType::Video | PlaylistItemType::LocalVideo | PlaylistItemType::LocalAudio => "movie",
            PlaylistItemType::Series
            | PlaylistItemType::SeriesInfo
            | PlaylistItemType::LocalSeries
            | PlaylistItemType::LocalSeriesInfo => "series",
        }
    } else {
        ""
    };

    let mut cap = ctx.base_url.len() + prefix_path.len() + ctx.username.len() + ctx.password.len() + 32; // separators and id
    if typed {
        cap += stream_type.len() + 1;
    }

    let rewritten_url = if typed {
        shared::concat_string!(
            cap = cap;
            ctx.base_url, "/", prefix_path, "/", stream_type, "/",
            ctx.username, "/", ctx.password, "/", &m3u_pli.virtual_id.to_string()
        )
    } else {
        shared::concat_string!(
            cap = cap;
            ctx.base_url, "/", prefix_path, "/",
            ctx.username, "/", ctx.password, "/", &m3u_pli.virtual_id.to_string()
        )
    };

    if append_extension {
        extract_extension_from_url(source_url)
            .map(|ext| shared::concat_string!(&rewritten_url, ext))
            .unwrap_or(rewritten_url)
    } else {
        rewritten_url
    }
}

fn resolve_effective_source_url<'a>(
    m3u_pli: &'a M3uPlaylistItem,
    input_by_name: &HashMap<Arc<str>, Arc<tuliprox_core::model::ConfigInput>>,
) -> Cow<'a, str> {
    if !m3u_pli.url.starts_with(PROVIDER_SCHEME_PREFIX) {
        return Cow::Borrowed(m3u_pli.url.as_ref());
    }

    input_by_name.get(&m3u_pli.input_name).map_or_else(
        || {
            error!(
                "Input '{}' not found while resolving provider URL '{}'",
                m3u_pli.input_name,
                sanitize_sensitive_info(&m3u_pli.url)
            );
            Cow::Borrowed(m3u_pli.url.as_ref())
        },
        |input| match input.resolve_url(&m3u_pli.url) {
            Ok(resolved) => match resolved {
                Cow::Borrowed(url) => Cow::Borrowed(url),
                Cow::Owned(url) => Cow::Owned(url),
            },
            Err(err) => {
                error!(
                    "Failed to resolve provider URL '{}' for input '{}': {}",
                    sanitize_sensitive_info(&m3u_pli.url),
                    m3u_pli.input_name,
                    sanitize_sensitive_info(&err.to_string())
                );
                Cow::Borrowed(m3u_pli.url.as_ref())
            }
        },
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn apply_rewrite(
    m3u_pli: M3uPlaylistItem,
    ctx: &UrlRewriteContext<'_>,
    target_id: u16,
    encrypt_secret: &[u8; 16],
    input_by_name: &HashMap<Arc<str>, Arc<tuliprox_core::model::ConfigInput>>,
    target_options: Option<&ConfigTargetOptions>,
    flags: M3uPlaylistIteratorFlagsSet,
    proxy_type: ProxyType,
) -> M3uPlaylistItem {
    apply_rewrite_with_signed(
        m3u_pli,
        ctx,
        target_id,
        encrypt_secret,
        input_by_name,
        target_options,
        flags,
        &HashSet::new(),
        proxy_type,
    )
}

/// Drops the provider catchup source (and any raw `catchup-source` attribute) from a live item.
/// A signed input never publishes it; with a user name over 255 bytes the catchup token
/// fails, so the attribute stays out instead of falling back to the provider source.
fn clear_catchup_source(item: &mut M3uPlaylistItem) {
    if let Some(StreamProperties::Live(live)) = &mut item.additional_properties {
        if let Some(catchup) = &mut live.catchup {
            catchup.source = None;
            catchup.extra_attributes.retain(|attribute| !attribute.name.eq_ignore_ascii_case("catchup-source"));
        }
    }
}

/// The Flussonic live file for a rewritten stream URL: the native player mode of the
/// catchup, or the plain time-shift marker when the item has no explicit catchup.
fn flussonic_live_file_for(m3u_pli: &M3uPlaylistItem, catchup_switched_off: bool) -> Option<&'static str> {
    m3u_pli
        .additional_properties
        .as_ref()
        .and_then(|properties| match properties {
            StreamProperties::Live(live) => live
                .catchup
                .as_ref()
                .and_then(shared::model::CatchupProperties::native_flussonic_player_mode)
                .map(flussonic_proxy_live_file),
            _ => None,
        })
        .or_else(|| {
            let has_no_explicit_catchup = m3u_pli.additional_properties.as_ref().is_none_or(|props| match props {
                StreamProperties::Live(live) => {
                    live.catchup.as_ref().is_none_or(shared::model::CatchupProperties::is_empty)
                }
                _ => true,
            });
            (!m3u_pli.time_shift.trim().is_empty() && has_no_explicit_catchup)
                .then_some(flussonic_proxy_live_file("flussonic"))
        })
        .filter(|_| !catchup_switched_off)
}

#[allow(clippy::too_many_arguments)]
fn apply_rewrite_with_signed(
    mut m3u_pli: M3uPlaylistItem,
    ctx: &UrlRewriteContext<'_>,
    target_id: u16,
    encrypt_secret: &[u8; 16],
    input_by_name: &HashMap<Arc<str>, Arc<tuliprox_core::model::ConfigInput>>,
    target_options: Option<&ConfigTargetOptions>,
    flags: M3uPlaylistIteratorFlagsSet,
    signed_inputs: &HashSet<Arc<str>>,
    proxy_type: ProxyType,
) -> M3uPlaylistItem {
    m3u_pli.logo = shared::model::persisted_resource_arc(&m3u_pli.logo);
    m3u_pli.logo_small = shared::model::persisted_resource_arc(&m3u_pli.logo_small);
    let is_redirect = proxy_type.is_redirect(m3u_pli.item_type)
        || target_options.and_then(|o| o.force_redirect.as_ref()).is_some_and(|f| f.has_cluster(m3u_pli.item_type));
    // A signed input always comes back to Tuliprox, whatever the mask setting says: only the
    // stream endpoint can issue the signed redirect.
    let signed_input = signed_inputs.contains(&m3u_pli.input_name);
    let should_rewrite_urls =
        signed_input || if is_redirect { flags.contains(M3uPlaylistIteratorFlags::MaskRedirectUrl) } else { true };

    let catchup_switched_off =
        matches!(&m3u_pli.additional_properties, Some(StreamProperties::Live(live)) if live.is_catchup_switched_off());
    // The stream endpoint decides on the stored channel, so the file is chosen before the source goes.
    let flussonic_live_file = flussonic_live_file_for(&m3u_pli, catchup_switched_off);
    if signed_input && ctx.username.len() > 255 {
        clear_catchup_source(&mut m3u_pli);
    }

    let effective_source_url = resolve_effective_source_url(&m3u_pli, input_by_name);
    let catchup_rewrite = if should_rewrite_urls && !catchup_switched_off {
        if let Some(StreamProperties::Live(live)) = m3u_pli.additional_properties.as_ref() {
            if let Some(catchup) = live.catchup.as_ref() {
                build_m3u_catchup_rewrite(
                    encrypt_secret,
                    ctx.base_url,
                    ctx.username,
                    ctx.password,
                    target_id,
                    m3u_pli.virtual_id.get(),
                    effective_source_url.as_ref(),
                    catchup,
                )
                .ok()
                .flatten()
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    if should_rewrite_urls {
        let stream_url = flussonic_live_file.map_or_else(
            || {
                build_rewritten_url(
                    ctx,
                    effective_source_url.as_ref(),
                    &m3u_pli,
                    flags.contains(M3uPlaylistIteratorFlags::IncludeTypeInUrl),
                    storage_const::M3U_STREAM_PATH,
                    true,
                )
            },
            |live_file| {
                let base = build_rewritten_url(
                    ctx,
                    effective_source_url.as_ref(),
                    &m3u_pli,
                    flags.contains(M3uPlaylistIteratorFlags::IncludeTypeInUrl),
                    storage_const::M3U_STREAM_PATH,
                    false,
                );
                shared::concat_string!(&base, "/", live_file)
            },
        );
        m3u_pli.t_stream_url = stream_url.intern();
    } else {
        m3u_pli.t_stream_url = match effective_source_url {
            Cow::Borrowed(_) => Arc::clone(&m3u_pli.url),
            Cow::Owned(url) => url.intern(),
        };
    }

    m3u_pli.t_resource_url = flags.contains(M3uPlaylistIteratorFlags::RewriteResource).then(|| {
        let source_url = if m3u_pli.logo.is_empty() { m3u_pli.logo_small.as_ref() } else { m3u_pli.logo.as_ref() };
        build_rewritten_url(ctx, source_url, &m3u_pli, false, storage_const::M3U_RESOURCE_PATH, false)
    });

    if let Some(rewrite) = catchup_rewrite {
        m3u_pli.t_catchup_mode = Some(rewrite.mode);
        m3u_pli.t_catchup_source = Some(rewrite.source);
    }
    if should_rewrite_urls {
        m3u_pli.upstream_user_agent = None;
    }

    m3u_pli
}

fn player_resource_url(
    item: &M3uPlaylistItem,
    source_url: &Arc<str>,
    field: &str,
    ctx: &UrlRewriteContext<'_>,
    policy: ResourceOutputPolicy,
) -> Arc<str> {
    match policy {
        ResourceOutputPolicy::Direct if shared::model::is_internal_resource_path(source_url) => {
            concat_path(ctx.base_url, source_url).intern()
        }
        ResourceOutputPolicy::Direct => Arc::clone(source_url),
        ResourceOutputPolicy::Proxy => {
            // Built in one step: the resource link is the rewritten item URL plus the requested field,
            // and an intermediate string would only be allocated to be copied.
            let virtual_id = item.virtual_id.to_string();
            shared::concat_string!(
                cap = ctx.base_url.len() + storage_const::M3U_RESOURCE_PATH.len()
                    + ctx.username.len() + ctx.password.len() + virtual_id.len() + field.len() + 8;
                ctx.base_url, "/", storage_const::M3U_RESOURCE_PATH, "/",
                ctx.username, "/", ctx.password, "/", &virtual_id, "/", field
            )
            .intern()
        }
        ResourceOutputPolicy::Blocked => "".intern(),
    }
}

/// Replaces the icons the player must not fetch itself.
///
/// Only a provably public destination may be handed to the player; everything else is served through
/// this instance, so a private address never reaches the client and a local media server still works.
async fn rewrite_player_resources_for_output(item: &mut M3uPlaylistItem, ctx: &UrlRewriteContext<'_>) {
    if !item.logo.is_empty() {
        let policy = classify_output_resource_url(&item.logo).await;
        item.logo = player_resource_url(item, &item.logo, "logo", ctx, policy);
    }
    if !item.logo_small.is_empty() {
        let policy = classify_output_resource_url(&item.logo_small).await;
        item.logo_small = player_resource_url(item, &item.logo_small, "logo_small", ctx, policy);
    }
}

/// Everything the M3U output pipeline needs for one item of one user.
///
/// The playlist iterators and the single-item lookup below have to answer with the same item for
/// the same user, so the per-item checks and the URL rewrite live here and both use them.
struct M3uItemPipeline {
    filter: Option<UserBouquetFilter>,
    user_filter: Option<Arc<shared::foundation::Filter>>,
    output_clusters: ClusterFlags,
    base_url: String,
    username: String,
    password: String,
    target_id: u16,
    proxy_type: ProxyType,
    target_options: Option<ConfigTargetOptions>,
    encrypt_secret: [u8; 16],
    input_by_name: HashMap<Arc<str>, Arc<tuliprox_core::model::ConfigInput>>,
    signed_inputs: Arc<HashSet<Arc<str>>>,
    flags: M3uPlaylistIteratorFlagsSet,
}

impl M3uItemPipeline {
    async fn new(cfg: &AppConfig, target: &ConfigTarget, user: &ProxyUserCredentials) -> Result<Self, TuliproxError> {
        let m3u_output = target.get_m3u_output().ok_or_else(|| {
            TuliproxError::Config(format!("Unexpected failure, missing m3u target output for target {}", target.name))
        })?;
        let filter = user_get_bouquet_filter(cfg, &user.username, TargetType::M3u, XtreamCluster::Live).await;
        let mut flags = M3uPlaylistIteratorFlagsSet::new();
        if m3u_output.include_type_in_url {
            flags.set(M3uPlaylistIteratorFlags::IncludeTypeInUrl);
        }
        if m3u_output.mask_redirect_url {
            flags.set(M3uPlaylistIteratorFlags::MaskRedirectUrl);
        }
        if cfg.is_reverse_proxy_resource_rewrite_enabled() {
            flags.set(M3uPlaylistIteratorFlags::RewriteResource);
        }
        let base_url = cfg.get_user_server_info(user).map(|si| si.get_base_url()).unwrap_or_default();
        let encrypt_secret = cfg.get_reverse_proxy_rewrite_secret().unwrap_or(cfg.encrypt_secret);
        let input_by_name: HashMap<Arc<str>, Arc<tuliprox_core::model::ConfigInput>> =
            cfg.sources.load().inputs.iter().map(|input| (Arc::clone(&input.name), Arc::clone(input))).collect();
        let signed_inputs = cfg.signed_input_names();

        Ok(Self {
            filter,
            user_filter: user.t_filter.clone(),
            output_clusters: user.output_clusters,
            base_url,
            username: user.username.clone(),
            password: user.password.clone(),
            target_id: target.id,
            proxy_type: user.proxy,
            target_options: target.options.clone(),
            encrypt_secret,
            input_by_name,
            signed_inputs,
            flags,
        })
    }

    /// The item the M3U output publishes for this user, or `None` when it is not part of it.
    #[inline]
    fn apply(&self, item: M3uPlaylistItem) -> Option<M3uPlaylistItem> {
        self.accepts(&item).then(|| self.rewrite(item))
    }

    /// Whether the item is part of this user's output.
    fn accepts(&self, item: &M3uPlaylistItem) -> bool {
        if !self.output_clusters.has_cluster(item.item_type) {
            return false;
        }

        if self.filter.as_ref().is_some_and(|filter| !filter.allows(&item.group)) {
            return false;
        }

        // per-user content filter (plan AND user), applied post-cache
        if let Some(user_filter) = &self.user_filter {
            let pli = shared::model::PlaylistItem::from(item);
            let provider = shared::foundation::ValueProvider { pli: &pli, match_as_ascii: false };
            if !user_filter.filter(&provider) {
                return false;
            }
        }
        true
    }

    fn rewrite(&self, item: M3uPlaylistItem) -> M3uPlaylistItem {
        let rewrite_ctx =
            UrlRewriteContext { base_url: &self.base_url, username: &self.username, password: &self.password };
        apply_rewrite_with_signed(
            item,
            &rewrite_ctx,
            self.target_id,
            &self.encrypt_secret,
            &self.input_by_name,
            self.target_options.as_ref(),
            self.flags,
            &self.signed_inputs,
            self.proxy_type,
        )
    }
}

/// Single item lookup of one user's M3U output.
///
/// The `HDHomeRun` tuner endpoints resolve the guide numbers they find in the target guide index
/// with this instead of walking the playlist. It answers with the same item the iterators publish,
/// and the per-user pipeline (bouquet, content filter, url rewrite) is prepared once for all the
/// candidates of one request.
pub struct M3uUserItemLookup<'a> {
    pipeline: M3uItemPipeline,
    cfg: &'a AppConfig,
    playlists: &'a PlaylistStorageState,
    target: &'a ConfigTarget,
}

impl<'a> M3uUserItemLookup<'a> {
    pub async fn new(
        cfg: &'a AppConfig,
        playlists: &'a PlaylistStorageState,
        target: &'a ConfigTarget,
        user: &ProxyUserCredentials,
    ) -> Result<Self, TuliproxError> {
        Ok(Self { pipeline: M3uItemPipeline::new(cfg, target, user).await?, cfg, playlists, target })
    }

    /// The item the output publishes for `stream_id`, or `None` when the playlist does not hold it
    /// or this user's filters exclude it.
    pub async fn get(&self, stream_id: u32) -> Option<M3uPlaylistItem> {
        match m3u_get_item_for_stream_id(stream_id, self.cfg, self.playlists, self.target).await {
            Ok(item) => self.pipeline.apply(item),
            Err(err) => {
                log::debug!("No m3u playlist item {stream_id} for target {}: {err}", self.target.name);
                None
            }
        }
    }
}

impl M3uPlaylistIterator {
    pub async fn new(
        cfg: &AppConfig,
        target: &ConfigTarget,
        user: &ProxyUserCredentials,
    ) -> Result<Self, TuliproxError> {
        Self::new_inner(cfg, target, user, false).await
    }

    async fn new_inner(
        cfg: &AppConfig,
        target: &ConfigTarget,
        user: &ProxyUserCredentials,
        apply_order: bool,
    ) -> Result<Self, TuliproxError> {
        // TODO use playlist memory cache, but be aware of sorting !

        let pipeline = M3uItemPipeline::new(cfg, target, user).await?;
        // As in the M3U bouquet, `live` stands for the groups of all item types.
        let order = if apply_order {
            match load_user_category_order(cfg, &user.username, TargetType::M3u).await {
                Ok(order) => order.and_then(|order| order.live),
                Err(err) => {
                    error!("Failed to read M3U category order of user '{}': {err}", user.username);
                    None
                }
            }
        } else {
            None
        };
        let config = cfg.config.load();
        let target_path = ensure_target_storage_path(&config, target.name.as_str()).await?;
        let m3u_path = m3u_get_file_path_for_db(&target_path);

        // One read lock, shared by the stream (LockedReceiverStream) and the background reader.
        // A second read lock on the same path would deadlock behind a queued writer.
        let file_lock = Arc::new(cfg.file_locks.read_lock(&m3u_path).await);
        let bg_lock = Arc::clone(&file_lock);

        let m3u_path = m3u_path.clone();
        let index_path = get_file_path_for_db_index(&m3u_path);
        let (tx, rx) = mpsc::channel::<Result<(M3uPlaylistItem, bool), TuliproxError>>(256);

        let m3u_path_for_log = m3u_path.clone();
        let index_path_for_log = index_path.clone();
        let join_error_tx = tx.clone();
        let handle = task::spawn_blocking(move || {
            let _guard = bg_lock;
            let reader = match open_playlist_reader::<u32, M3uPlaylistItem, u32>(
                &m3u_path,
                &index_path,
                Some("Sorted index error for m3u, fallback"),
            ) {
                Ok(reader) => reader,
                Err(err) => {
                    error!("Failed to open M3U playlist DB {}: {err}", m3u_path.display());
                    let _ = tx.blocking_send(Err(err));
                    return;
                }
            };

            match &order {
                Some(order) => send_ordered_items(reader, &m3u_path, order, &pipeline, &tx),
                None => send_items(reader, |item| pipeline.apply(item), &tx),
            }
        });
        tokio::spawn(async move {
            if let Err(err) = handle.await {
                error!(
                    "M3U playlist iterator task failed for {} (index {}): {err}",
                    m3u_path_for_log.display(),
                    index_path_for_log.display()
                );
                let _ = join_error_tx
                    .send(Err(TuliproxError::RepositoryM3u(format!(
                        "M3U playlist iterator task failed for {}: {err}",
                        m3u_path_for_log.display()
                    ))))
                    .await;
            }
        });

        Ok(Self {
            inner: LockedReceiverStream::new_shared(rx, file_lock), // Save lock inside struct
        })
    }
}

impl Stream for M3uPlaylistIterator {
    type Item = Result<(M3uPlaylistItem, bool), TuliproxError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

type M3uItemSender = mpsc::Sender<Result<(M3uPlaylistItem, bool), TuliproxError>>;

fn send_items<E: std::fmt::Display>(
    reader: impl Iterator<Item = Result<(u32, M3uPlaylistItem), E>>,
    publish: impl Fn(M3uPlaylistItem) -> Option<M3uPlaylistItem>,
    tx: &M3uItemSender,
) {
    let mut pending: Option<M3uPlaylistItem> = None;
    for entry in reader {
        let item = match entry {
            Ok((_, item)) => item,
            Err(err) => {
                error!("Skipping unreadable M3U playlist entry: {err}");
                continue;
            }
        };

        let Some(item) = publish(item) else {
            continue;
        };

        if let Some(prev) = pending.replace(item) {
            if tx.blocking_send(Ok((prev, true))).is_err() {
                return;
            }
        }
    }

    if let Some(last) = pending {
        let _ = tx.blocking_send(Ok((last, false)));
    }
}

/// Sends the playlist sorted by group. The first pass keeps only the id and the group number of
/// every item the user gets, the second one reads these items by id in the new order. Both run under
/// one read lock, so a client that is gone ends the work at once.
fn send_ordered_items(
    reader: impl Iterator<Item = std::io::Result<(u32, M3uPlaylistItem)>>,
    m3u_path: &Path,
    order: &UserCategoryOrder,
    pipeline: &M3uItemPipeline,
    tx: &M3uItemSender,
) {
    let mut group_numbers: HashMap<Arc<str>, usize> = HashMap::new();
    let mut records: Vec<(u32, usize)> = Vec::new();
    for entry in reader {
        if tx.is_closed() {
            return;
        }
        match entry {
            Ok((id, item)) if pipeline.accepts(&item) => {
                let next = group_numbers.len();
                records.push((id, *group_numbers.entry(item.group).or_insert(next)));
            }
            Ok(_) => {}
            Err(err) => error!("Skipping unreadable M3U playlist entry: {err}"),
        }
    }
    if records.is_empty() {
        return;
    }

    let mut query = match BPlusTreeQuery::<u32, M3uPlaylistItem>::try_new(m3u_path) {
        Ok(query) => query,
        Err(err) => {
            error!("Failed to open M3U playlist DB {} for the ordered output: {err}", m3u_path.display());
            let _ = tx.blocking_send(Err(TuliproxError::Config(format!(
                "Could not open BPlusTreeQuery {} - {err}",
                m3u_path.display()
            ))));
            return;
        }
    };

    let mut groups: Vec<(Arc<str>, usize)> = group_numbers.into_iter().collect();
    // Provider order first: groups the user did not list keep it.
    groups.sort_unstable_by_key(|(_, number)| *number);
    order.sort_by_name(&mut groups, |(name, _)| name.as_ref());
    let mut ranks = vec![0_usize; groups.len()];
    for (rank, (_, number)) in groups.iter().enumerate() {
        ranks[*number] = rank;
    }
    // Stable, so the items of a group keep the provider order.
    records.sort_by_key(|(_, number)| ranks[*number]);

    let items = records.into_iter().filter_map(|(id, _)| match query.query_zero_copy(&id) {
        Ok(Some(item)) => Some(Ok((id, item))),
        Ok(None) => {
            error!("Skipping M3U playlist item {id}: missing in the ordered output");
            None
        }
        Err(err) => Some(Err(err)),
    });
    send_items(items, |item| Some(pipeline.rewrite(item)), tx);
}

fn build_proxy_xmltv_url_tvg(base_url: &str, username: &str, password: &str, select_m3u: bool) -> Option<String> {
    let base = base_url.trim_end_matches('/');
    if base.is_empty() || username.is_empty() || password.is_empty() {
        return None;
    }
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("username", username).append_pair("password", password);
    if select_m3u {
        query.append_pair("output", TargetType::M3u.as_str());
    }
    let query = query.finish();
    Some(format!("{base}/xmltv.php?{query}"))
}

type M3uTextStream = Pin<Box<dyn Stream<Item = Result<String, String>> + Send>>;

/// Owned rewrite inputs of the text output, so that resource rewriting can run per item without
/// re-deriving them.
struct ResourceRewrite {
    base_url: String,
    username: String,
    password: String,
}

/// Serializes playlist items into M3U lines, rewriting the icons the player must not fetch itself.
///
/// Resource rewriting and serialization run here rather than in the reading task: classifying a
/// destination resolves a name, which must not block the blocking task that reads the playlist.
fn m3u_text_stream(
    items: impl Stream<Item = Result<(M3uPlaylistItem, bool), TuliproxError>> + Send + 'static,
    target_options: Option<Arc<ConfigTargetOptions>>,
    rewrite: Arc<ResourceRewrite>,
    rewrite_resources: bool,
) -> M3uTextStream {
    Box::pin(items.then(move |entry| {
        let rewrite = Arc::clone(&rewrite);
        let target_options = target_options.clone();
        async move {
            let (mut item, _has_next) = entry.map_err(|error| error.to_string())?;
            if !rewrite_resources {
                let ctx = UrlRewriteContext {
                    base_url: &rewrite.base_url,
                    username: &rewrite.username,
                    password: &rewrite.password,
                };
                rewrite_player_resources_for_output(&mut item, &ctx).await;
            }
            Ok(item.to_m3u(target_options.as_deref(), true))
        }
    }))
}

pub struct M3uPlaylistM3uTextIterator {
    inner: M3uTextStream,
    started: bool,
    url_tvg: Option<String>,
    player_api_path: Option<String>,
}

impl M3uPlaylistM3uTextIterator {
    pub async fn new(
        cfg: &AppConfig,
        target: &ConfigTarget,
        user: &ProxyUserCredentials,
        player_api_path: Option<String>,
    ) -> Result<Self, TuliproxError> {
        let base_url = cfg.get_user_server_info(user).map(|server| server.get_base_url()).unwrap_or_default();
        let url_tvg = build_proxy_xmltv_url_tvg(
            &base_url,
            &user.username,
            &user.password,
            target.movie_guide_channels().is_some(),
        );
        let target_options = target.options.clone().map(Arc::new);
        let rewrite =
            Arc::new(ResourceRewrite { base_url, username: user.username.clone(), password: user.password.clone() });
        let rewrite_resources = cfg.is_reverse_proxy_resource_rewrite_enabled();
        let items = M3uPlaylistIterator::new_inner(cfg, target, user, true).await?;
        let inner = m3u_text_stream(items, target_options, rewrite, rewrite_resources);
        Ok(Self { inner, started: false, url_tvg, player_api_path })
    }
}

impl Stream for M3uPlaylistM3uTextIterator {
    type Item = Result<String, String>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if !self.started {
            self.started = true;
            let header = match (&self.url_tvg, self.player_api_path.as_deref()) {
                (Some(url), Some(path)) => {
                    format!("#EXTM3U url-tvg=\"{url}\" x-tvg-url=\"{url}\" x-tuliprox-player-api=\"{path}\"")
                }
                (Some(url), None) => format!("#EXTM3U url-tvg=\"{url}\" x-tvg-url=\"{url}\""),
                (None, Some(path)) => format!("#EXTM3U x-tuliprox-player-api=\"{path}\""),
                (None, None) => "#EXTM3U".to_string(),
            };
            return Poll::Ready(Some(Ok(header)));
        }

        self.inner.as_mut().poll_next(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        apply_rewrite, apply_rewrite_with_signed, build_proxy_xmltv_url_tvg, m3u_text_stream,
        rewrite_player_resources_for_output, M3uPlaylistIterator, M3uPlaylistIteratorFlags,
        M3uPlaylistIteratorFlagsSet, M3uPlaylistM3uTextIterator, ResourceRewrite, UrlRewriteContext,
    };
    use crate::{
        bplustree::BPlusTree,
        ensure_target_storage_path, m3u_get_file_path_for_db, save_user_bouquet,
        test_config::{app_config_from, app_config_in, empty_paths, target_with_output},
        LockedReceiverStream,
    };
    use base64::Engine;
    use futures::{poll, StreamExt};
    use shared::{
        model::{
            CatchupProperties, ClusterFlags, LiveStreamProperties, M3uPlaylistItem, PlaylistBouquetDto,
            PlaylistClusterBouquetDto, PlaylistClusterCategoryOrderDto, PlaylistItemType, ProviderUrlSelectionPolicy,
            ProxyType, StreamProperties, UserCategoryOrder, VirtualId,
        },
        utils::Internable,
    };
    use std::{
        collections::{HashMap, HashSet},
        sync::{atomic::AtomicUsize, Arc},
        time::Duration,
    };
    use tokio::{sync::mpsc, time::timeout};
    use tuliprox_core::model::{
        AppConfig, Config, ConfigInput, ConfigProvider, ConfigTarget, M3uTargetOutput, ProviderDnsCache,
        ProxyUserCredentials, TargetOutput,
    };

    fn provider_input() -> Arc<ConfigInput> {
        Arc::new(ConfigInput {
            name: "example1".intern(),
            provider_configs: Some(vec![Arc::new(ConfigProvider {
                name: "example".intern(),
                urls: vec!["http://example.com".intern()],
                provider_url_selection_policy: ProviderUrlSelectionPolicy::ResumeLastWorking,
                current_url_index: AtomicUsize::new(0),
                dns: None,
                dns_cache: Arc::new(ProviderDnsCache::default()),
            })]),
            ..ConfigInput::default()
        })
    }

    fn m3u_item(url: &str) -> M3uPlaylistItem {
        M3uPlaylistItem {
            virtual_id: VirtualId::new(813_294),
            provider_id: "813294".intern(),
            name: "France 4K".intern(),
            chno: 0,
            logo: "".intern(),
            logo_small: "".intern(),
            group: "FR| FRANCE 4K".intern(),
            title: "France 4K".intern(),
            parent_code: "".intern(),
            audio_track: "".intern(),
            time_shift: "".intern(),
            rec: "".intern(),
            url: url.intern(),
            epg_channel_id: None,
            input_name: "example1".intern(),
            item_type: PlaylistItemType::Live,
            t_stream_url: "".intern(),
            t_resource_url: None,
            t_catchup_source: None,
            t_catchup_mode: None,
            source_ordinal: 0,
            additional_properties: None,
            input_stream_id: "813294".intern(),
            upstream_user_agent: None,
            input_url: "".intern(),
        }
    }

    #[test]
    fn redirect_without_mask_resolves_provider_scheme_url() {
        let input = provider_input();
        let input_by_name = HashMap::from([(Arc::clone(&input.name), input)]);
        let ctx = UrlRewriteContext { base_url: "https://example.com", username: "user", password: "pass" };
        let rewritten = apply_rewrite(
            m3u_item("provider://example/live/user/pass/813294.ts"),
            &ctx,
            1,
            &[7u8; 16],
            &input_by_name,
            None,
            M3uPlaylistIteratorFlagsSet::new(),
            ProxyType::Redirect,
        );

        assert_eq!(rewritten.t_stream_url.as_ref(), "http://example.com/live/user/pass/813294.ts");
    }

    #[test]
    fn redirect_without_mask_keeps_regular_url() {
        let input_by_name = HashMap::new();
        let ctx = UrlRewriteContext { base_url: "https://example.com", username: "user", password: "pass" };
        let rewritten = apply_rewrite(
            m3u_item("http://example.com/live/user/pass/813294.ts"),
            &ctx,
            1,
            &[7u8; 16],
            &input_by_name,
            None,
            M3uPlaylistIteratorFlagsSet::new(),
            ProxyType::Redirect,
        );

        assert_eq!(rewritten.t_stream_url.as_ref(), "http://example.com/live/user/pass/813294.ts");
    }

    #[test]
    fn signed_input_is_rewritten_even_without_mask() {
        // A signed input never publishes the raw provider URL, whatever mask_redirect_url says.
        let input_by_name = HashMap::new();
        let ctx = UrlRewriteContext { base_url: "https://example.com", username: "user", password: "pass" };
        let signed_inputs = HashSet::from(["example1".intern()]);
        let rewritten = apply_rewrite_with_signed(
            m3u_item("http://example.com/live/user/pass/813294.ts"),
            &ctx,
            1,
            &[7u8; 16],
            &input_by_name,
            None,
            M3uPlaylistIteratorFlagsSet::new(),
            &signed_inputs,
            ProxyType::Redirect,
        );

        assert_eq!(rewritten.t_stream_url.as_ref(), "https://example.com/m3u-stream/user/pass/813294.ts");
    }

    #[test]
    fn redirect_without_mask_still_rewrites_private_logo() {
        let input_by_name = HashMap::new();
        let ctx = UrlRewriteContext { base_url: "https://example.com", username: "user", password: "pass" };
        let mut item = m3u_item("http://example.com/live/813294.ts");
        item.logo = "http://192.168.1.20/logo.png".intern();
        let mut flags = M3uPlaylistIteratorFlagsSet::new();
        flags.set(M3uPlaylistIteratorFlags::RewriteResource);

        let rewritten = apply_rewrite(item, &ctx, 1, &[7u8; 16], &input_by_name, None, flags, ProxyType::Redirect);

        assert_eq!(rewritten.t_stream_url.as_ref(), "http://example.com/live/813294.ts");
        assert_eq!(rewritten.t_resource_url.as_deref(), Some("https://example.com/resource/m3u/user/pass/813294"));
        assert!(!rewritten.to_m3u(None, true).contains("192.168.1.20"));
    }

    #[tokio::test]
    async fn disabled_resource_rewrite_keeps_public_logo_and_proxies_private_logo() {
        let input_by_name = HashMap::new();
        let ctx = UrlRewriteContext { base_url: "https://proxy.example", username: "user", password: "pass" };
        let mut item = m3u_item("http://provider.example/live/813294.ts");
        let old_locator =
            rmp_serde::to_vec(&("example1", "http://192.168.1.20/logo.png")).expect("persisted logo locator");
        item.logo =
            format!("resource://v1/{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(old_locator)).intern();
        item.logo_small = "http://8.8.8.8/public.png".intern();
        let mut item = apply_rewrite(
            item,
            &ctx,
            1,
            &[7u8; 16],
            &input_by_name,
            None,
            M3uPlaylistIteratorFlagsSet::new(),
            ProxyType::Redirect,
        );

        rewrite_player_resources_for_output(&mut item, &ctx).await;

        let playlist = item.to_m3u(None, true);
        assert!(playlist.contains("tvg-logo=\"https://proxy.example/resource/m3u/user/pass/813294/logo\""));
        assert!(playlist.contains("tvg-logo-small=\"http://8.8.8.8/public.png\""));
        assert!(!playlist.contains("192.168.1.20"));
    }

    #[test]
    fn upstream_user_agent_is_only_exposed_for_direct_provider_urls() {
        let input_by_name = HashMap::new();
        let ctx = UrlRewriteContext { base_url: "https://example.com", username: "user", password: "pass" };
        let mut direct_item = m3u_item("http://example.com/live/user/pass/813294.ts");
        direct_item.upstream_user_agent = Some("Provider-UA".intern());

        let direct = apply_rewrite(
            direct_item.clone(),
            &ctx,
            1,
            &[7u8; 16],
            &input_by_name,
            None,
            M3uPlaylistIteratorFlagsSet::new(),
            ProxyType::Redirect,
        );
        let reverse = apply_rewrite(
            direct_item,
            &ctx,
            1,
            &[7u8; 16],
            &input_by_name,
            None,
            M3uPlaylistIteratorFlagsSet::new(),
            ProxyType::Reverse(None),
        );
        let mut masked_flags = M3uPlaylistIteratorFlagsSet::new();
        masked_flags.set(M3uPlaylistIteratorFlags::MaskRedirectUrl);
        let masked_redirect =
            apply_rewrite(direct.clone(), &ctx, 1, &[7u8; 16], &input_by_name, None, masked_flags, ProxyType::Redirect);

        assert!(direct.to_m3u(None, false).contains("#EXTVLCOPT:http-user-agent=Provider-UA"));
        assert!(!reverse.to_m3u(None, true).contains("#EXTVLCOPT:http-user-agent"));
        assert!(!masked_redirect.to_m3u(None, true).contains("#EXTVLCOPT:http-user-agent"));
    }

    #[test]
    fn redirect_without_mask_preserves_provider_scheme_url_when_input_is_missing() {
        let input_by_name = HashMap::new();
        let ctx = UrlRewriteContext { base_url: "https://example.com", username: "user", password: "pass" };
        let rewritten = apply_rewrite(
            m3u_item("provider://example/live/user/pass/813294.ts"),
            &ctx,
            1,
            &[7u8; 16],
            &input_by_name,
            None,
            M3uPlaylistIteratorFlagsSet::new(),
            ProxyType::Redirect,
        );

        assert_eq!(rewritten.t_stream_url.as_ref(), "provider://example/live/user/pass/813294.ts");
    }

    #[test]
    fn masked_redirect_uses_resolved_provider_source_for_rewritten_url() {
        let input = provider_input();
        let input_by_name = HashMap::from([(Arc::clone(&input.name), input)]);
        let mut flags = M3uPlaylistIteratorFlagsSet::new();
        flags.set(M3uPlaylistIteratorFlags::MaskRedirectUrl);
        let ctx = UrlRewriteContext { base_url: "https://example.com", username: "user", password: "pass" };
        let rewritten = apply_rewrite(
            m3u_item("provider://example/live/user/pass/813294.ts"),
            &ctx,
            1,
            &[7u8; 16],
            &input_by_name,
            None,
            flags,
            ProxyType::Redirect,
        );

        assert_eq!(rewritten.t_stream_url.as_ref(), "https://example.com/m3u-stream/user/pass/813294.ts");
    }

    #[test]
    fn explicit_flussonic_modes_use_native_hls_and_ts_live_paths() {
        let ctx = UrlRewriteContext { base_url: "https://example.com", username: "user", password: "pass" };
        for (mode, source_url, expected_suffix) in [
            ("flussonic", "http://provider/ch/index.m3u8", "/813294/index.m3u8"),
            ("flussonic-ts", "http://provider/ch/channel.ts", "/813294/mpegts"),
        ] {
            let mut item = m3u_item(source_url);
            item.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
                catchup: Some(CatchupProperties { catchup_type: Some(mode.intern()), ..CatchupProperties::default() }),
                ..LiveStreamProperties::default()
            })));
            let rewritten = apply_rewrite(
                item,
                &ctx,
                1,
                &[7u8; 16],
                &HashMap::new(),
                None,
                M3uPlaylistIteratorFlagsSet::new(),
                ProxyType::Reverse(None),
            );
            assert!(rewritten.t_stream_url.ends_with(expected_suffix));
            assert!(rewritten.t_catchup_source.is_none());
        }
    }

    #[test]
    fn append_mode_keeps_existing_flat_live_path() {
        let mut item = m3u_item("http://provider/ch/index.m3u8");
        item.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
            catchup: Some(CatchupProperties {
                mode: Some("append".intern()),
                source: Some("?utcstart=${timestamp}&offset=-${offset}".intern()),
                ..CatchupProperties::default()
            }),
            ..LiveStreamProperties::default()
        })));
        let rewritten = apply_rewrite(
            item,
            &UrlRewriteContext { base_url: "https://example.com", username: "user", password: "pass" },
            1,
            &[7u8; 16],
            &HashMap::new(),
            None,
            M3uPlaylistIteratorFlagsSet::new(),
            ProxyType::Reverse(None),
        );

        assert_eq!(rewritten.t_stream_url.as_ref(), "https://example.com/m3u-stream/user/pass/813294.m3u8");
        assert!(rewritten.t_catchup_source.is_some());
    }

    #[test]
    fn append_mode_with_days_keeps_existing_flat_live_path() {
        let mut item = m3u_item("http://provider/ch/index.m3u8");
        item.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
            catchup: Some(CatchupProperties {
                mode: Some("append".intern()),
                days: Some("7".intern()),
                source: Some("?utcstart=${timestamp}&offset=-${offset}".intern()),
                ..CatchupProperties::default()
            }),
            ..LiveStreamProperties::default()
        })));
        let rewritten = apply_rewrite(
            item,
            &UrlRewriteContext { base_url: "https://example.com", username: "user", password: "pass" },
            1,
            &[7u8; 16],
            &HashMap::new(),
            None,
            M3uPlaylistIteratorFlagsSet::new(),
            ProxyType::Reverse(None),
        );

        assert_eq!(rewritten.t_stream_url.as_ref(), "https://example.com/m3u-stream/user/pass/813294.m3u8");
        assert!(rewritten.t_catchup_source.is_some());
    }

    #[test]
    fn switched_off_item_gets_no_catchup_rewrite_or_flussonic_live_file() {
        let ctx = UrlRewriteContext { base_url: "https://example.com", username: "user", password: "pass" };
        // Stored catchup data or a stale timeshift must not revive a switched-off channel.
        for (mode, catchup) in [
            (
                "append",
                CatchupProperties {
                    mode: Some("append".intern()),
                    days: Some("7".intern()),
                    source: Some("?utcstart=${timestamp}&offset=-${offset}".intern()),
                    ..CatchupProperties::default()
                },
            ),
            (
                "flussonic",
                CatchupProperties { catchup_type: Some("flussonic".intern()), ..CatchupProperties::default() },
            ),
        ] {
            let mut item = m3u_item("http://provider/ch/index.m3u8");
            item.time_shift = "7".intern();
            item.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
                catchup: Some(catchup),
                catchup_disabled: true,
                ..LiveStreamProperties::default()
            })));
            let rewritten = apply_rewrite(
                item,
                &ctx,
                1,
                &[7u8; 16],
                &HashMap::new(),
                None,
                M3uPlaylistIteratorFlagsSet::new(),
                ProxyType::Reverse(None),
            );
            assert_eq!(rewritten.t_catchup_source, None, "{mode} catchup source must stay empty");
            assert_eq!(rewritten.t_catchup_mode, None, "{mode} catchup mode must stay empty");
            assert_eq!(
                rewritten.t_stream_url.as_ref(),
                "https://example.com/m3u-stream/user/pass/813294.m3u8",
                "{mode} must keep the flat live path"
            );
        }

        // Marker with only a stale timeshift: no flussonic live file either.
        let mut item = m3u_item("http://provider/ch/index.m3u8");
        item.time_shift = "7".intern();
        item.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
            catchup_disabled: true,
            ..LiveStreamProperties::default()
        })));
        let rewritten = apply_rewrite(
            item,
            &ctx,
            1,
            &[7u8; 16],
            &HashMap::new(),
            None,
            M3uPlaylistIteratorFlagsSet::new(),
            ProxyType::Reverse(None),
        );
        assert_eq!(rewritten.t_stream_url.as_ref(), "https://example.com/m3u-stream/user/pass/813294.m3u8");
    }

    #[test]
    fn signed_input_with_overlong_username_leaves_the_provider_catchup_source_out() {
        let mut item = m3u_item("http://provider/ch/index.m3u8");
        item.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
            catchup: Some(CatchupProperties {
                mode: Some("append".intern()),
                source: Some("?utcstart=${timestamp}&offset=-${offset}".intern()),
                ..CatchupProperties::default()
            }),
            ..LiveStreamProperties::default()
        })));
        let signed_inputs: HashSet<Arc<str>> = HashSet::from([Arc::from("example1")]);

        let short_ctx = UrlRewriteContext { base_url: "https://example.com", username: "user", password: "pass" };
        let rewritten = apply_rewrite_with_signed(
            item.clone(),
            &short_ctx,
            1,
            &[7u8; 16],
            &HashMap::new(),
            None,
            M3uPlaylistIteratorFlagsSet::new(),
            &signed_inputs,
            ProxyType::Reverse(None),
        );
        assert!(rewritten.t_catchup_source.is_some(), "a short user name keeps the rewritten catchup source");

        let long_username = "u".repeat(256);
        let long_ctx =
            UrlRewriteContext { base_url: "https://example.com", username: &long_username, password: "pass" };
        let rewritten = apply_rewrite_with_signed(
            item,
            &long_ctx,
            1,
            &[7u8; 16],
            &HashMap::new(),
            None,
            M3uPlaylistIteratorFlagsSet::new(),
            &signed_inputs,
            ProxyType::Reverse(None),
        );
        assert_eq!(rewritten.t_catchup_source, None, "the catchup token fails for an overlong user name");
        let line = rewritten.to_m3u(None, true);
        assert!(!line.contains("catchup-source"), "the provider source must stay out: {line}");
        assert!(!line.contains("utcstart"), "the provider source must stay out: {line}");
    }

    #[test]
    fn a_dropped_catchup_source_does_not_change_the_live_address() {
        let mut item = m3u_item("http://provider/ch/1");
        item.time_shift = "7".intern();
        item.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
            catchup: Some(CatchupProperties {
                source: Some("http://provider/ch/1?utc=${start}".intern()),
                ..CatchupProperties::default()
            }),
            ..LiveStreamProperties::default()
        })));
        let stream_url = |username: &str| {
            let ctx = UrlRewriteContext { base_url: "https://example.com", username, password: "pass" };
            let rewritten = apply_rewrite_with_signed(
                item.clone(),
                &ctx,
                1,
                &[7u8; 16],
                &HashMap::new(),
                None,
                M3uPlaylistIteratorFlagsSet::new(),
                &HashSet::from([Arc::from("example1")]),
                ProxyType::Reverse(None),
            );
            rewritten.t_stream_url.replace(username, "user")
        };
        assert_eq!(stream_url(&"u".repeat(256)), stream_url("name"));
        assert!(!stream_url(&"u".repeat(256)).ends_with("/index.m3u8"));
    }

    #[test]
    fn proxy_xmltv_url_uses_user_server_path_and_encoded_credentials() {
        assert_eq!(
            build_proxy_xmltv_url_tvg("https://proxy.example/iptv/", "u ser", "p&ss", false).as_deref(),
            Some("https://proxy.example/iptv/xmltv.php?username=u+ser&password=p%26ss")
        );
        assert_eq!(
            build_proxy_xmltv_url_tvg("https://proxy.example/iptv/", "u ser", "p&ss", true).as_deref(),
            Some("https://proxy.example/iptv/xmltv.php?username=u+ser&password=p%26ss&output=m3u")
        );
        assert_eq!(build_proxy_xmltv_url_tvg("", "user", "pass", false), None);
    }

    #[tokio::test]
    async fn m3u_text_output_proxies_private_logo_when_resource_rewrite_is_disabled() {
        let mut item = m3u_item("http://provider.example/live/813294.ts");
        item.logo = "http://192.168.1.20/logo.png".intern();
        item.logo_small = "http://8.8.8.8/public.png".intern();
        let rewrite = Arc::new(ResourceRewrite {
            base_url: "https://proxy.example".to_string(),
            username: "user".to_string(),
            password: "pass".to_string(),
        });

        let lines: Vec<_> =
            m3u_text_stream(futures::stream::iter(vec![Ok((item, false))]), None, rewrite, false).collect().await;

        let line = lines[0].as_ref().expect("item line");
        assert!(line.contains("tvg-logo=\"https://proxy.example/resource/m3u/user/pass/813294/logo\""), "{line}");
        assert!(line.contains("tvg-logo-small=\"http://8.8.8.8/public.png\""), "{line}");
        assert!(!line.contains("192.168.1.20"), "{line}");
    }

    #[tokio::test]
    async fn m3u_text_output_uses_the_stream_link_when_resource_rewrite_is_enabled() {
        let mut item = m3u_item("http://provider.example/live/813294.ts");
        item.logo = "http://192.168.1.20/logo.png".intern();
        let rewrite = Arc::new(ResourceRewrite {
            base_url: "https://proxy.example".to_string(),
            username: "user".to_string(),
            password: "pass".to_string(),
        });
        let mut flags = M3uPlaylistIteratorFlagsSet::new();
        flags.set(M3uPlaylistIteratorFlags::RewriteResource);
        let item = apply_rewrite(
            item,
            &UrlRewriteContext { base_url: "https://proxy.example", username: "user", password: "pass" },
            1,
            &[7u8; 16],
            &HashMap::new(),
            None,
            flags,
            ProxyType::Redirect,
        );

        let lines: Vec<_> =
            m3u_text_stream(futures::stream::iter(vec![Ok((item, false))]), None, rewrite, true).collect().await;

        let line = lines[0].as_ref().expect("item line");
        assert!(line.contains("tvg-logo=\"https://proxy.example/resource/m3u/user/pass/813294/logo\""), "{line}");
        assert!(!line.contains("192.168.1.20"), "{line}");
    }

    #[tokio::test]
    async fn m3u_text_output_never_leaks_media_server_logo_urls() {
        const MEDIA_SERVER_LOGO: &str = "media-server://image/plex/plex/server/14692?image_path=%2Fthumb";
        for resource_rewrite in [false, true] {
            let mut item = m3u_item("media-server://plex/server/14692");
            item.logo = MEDIA_SERVER_LOGO.intern();
            let rewrite = Arc::new(ResourceRewrite {
                base_url: "https://proxy.example".to_string(),
                username: "user".to_string(),
                password: "pass".to_string(),
            });
            let mut flags = M3uPlaylistIteratorFlagsSet::new();
            if resource_rewrite {
                flags.set(M3uPlaylistIteratorFlags::RewriteResource);
            }
            let item = apply_rewrite(
                item,
                &UrlRewriteContext { base_url: "https://proxy.example", username: "user", password: "pass" },
                1,
                &[7u8; 16],
                &HashMap::new(),
                None,
                flags,
                ProxyType::Redirect,
            );

            let lines: Vec<_> =
                m3u_text_stream(futures::stream::iter(vec![Ok((item, false))]), None, rewrite, resource_rewrite)
                    .collect()
                    .await;

            let line = lines[0].as_ref().expect("item line");
            assert!(line.contains("tvg-logo=\"https://proxy.example/resource/m3u/user/pass/"), "{line}");
            assert!(!line.contains("media-server://image"), "resource_rewrite={resource_rewrite}: {line}");
        }
    }

    // Regression lock: never forward the provider's source `url-tvg`. Without
    // configured Tuliprox server information, the header stays bare.
    #[tokio::test]
    async fn m3u_text_iterator_emits_bare_extm3u_header_without_proxying_source_url_tvg() {
        let mut text_iter = M3uPlaylistM3uTextIterator {
            inner: Box::pin(futures::stream::empty::<Result<String, String>>()),
            started: false,
            url_tvg: None,
            player_api_path: None,
        };

        let first = text_iter.next().await;
        assert_eq!(
            first.as_ref().and_then(|line| line.as_deref().ok()),
            Some("#EXTM3U"),
            "EXTM3U header must be bare, never contain url-tvg"
        );

        let second = text_iter.next().await;
        assert_eq!(second, None, "inner channel is closed, so no item lines should follow");
    }

    #[tokio::test]
    async fn m3u_text_iterator_emits_proxy_xmltv_header_when_configured() {
        let mut text_iter = M3uPlaylistM3uTextIterator {
            inner: Box::pin(futures::stream::empty::<Result<String, String>>()),
            started: false,
            url_tvg: Some("https://proxy.example/xmltv.php?username=user&password=pass".to_string()),
            player_api_path: None,
        };

        let first = text_iter.next().await;
        assert_eq!(
            first.as_ref().and_then(|line| line.as_deref().ok()),
            Some(
                "#EXTM3U url-tvg=\"https://proxy.example/xmltv.php?username=user&password=pass\" x-tvg-url=\"https://proxy.example/xmltv.php?username=user&password=pass\""
            )
        );
    }

    #[tokio::test]
    async fn m3u_text_iterator_emits_player_api_path_in_extm3u_header() {
        let mut text_iter = M3uPlaylistM3uTextIterator {
            inner: Box::pin(futures::stream::empty::<Result<String, String>>()),
            started: false,
            url_tvg: Some("U".to_string()),
            player_api_path: Some("/ui".to_string()),
        };
        let first = text_iter.next().await;
        assert_eq!(
            first.as_ref().and_then(|line| line.as_deref().ok()),
            Some("#EXTM3U url-tvg=\"U\" x-tvg-url=\"U\" x-tuliprox-player-api=\"/ui\"")
        );

        let mut text_iter_no_tvg = M3uPlaylistM3uTextIterator {
            inner: Box::pin(futures::stream::empty::<Result<String, String>>()),
            started: false,
            url_tvg: None,
            player_api_path: Some("/ui".to_string()),
        };
        let first_no_tvg = text_iter_no_tvg.next().await;
        assert_eq!(
            first_no_tvg.as_ref().and_then(|line| line.as_deref().ok()),
            Some("#EXTM3U x-tuliprox-player-api=\"/ui\"")
        );
    }

    #[tokio::test]
    async fn iterator_forwards_one_storage_error_then_ends() {
        let (tx, rx) = mpsc::channel(2);
        assert!(tx.send(Ok((m3u_item("http://example.test/live.ts"), true))).await.is_ok());
        assert!(tx.send(Err(shared::error::TuliproxError::RepositoryM3u("corrupt page"))).await.is_ok());
        drop(tx);

        let mut iterator = M3uPlaylistIterator { inner: LockedReceiverStream::new_empty(rx) };
        assert!(iterator.next().await.is_some_and(|entry| entry.is_ok()));
        assert!(iterator.next().await.is_some_and(|entry| entry.is_err()));
        assert!(iterator.next().await.is_none());
    }

    /// The iterator holds one read lock shared by its stream and its producer. The
    /// old shape took two on the same path, which deadlocked behind a queued writer.
    #[tokio::test]
    async fn iterator_holds_one_shared_read_lock_until_it_is_dropped() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let app_config = app_config_in(temp.path());
        let target = target_with_output(
            "lock-target",
            TargetOutput::M3u(M3uTargetOutput {
                filename: None,
                include_type_in_url: false,
                mask_redirect_url: false,
                filter: None,
            }),
        );
        let target_path = ensure_target_storage_path(&app_config.config.load(), &target.name)
            .await
            .expect("target storage should be created");
        let m3u_path = m3u_get_file_path_for_db(&target_path);
        std::fs::create_dir_all(m3u_path.parent().expect("parent dir")).expect("storage dir should be created");
        // More entries than the channel depth: the producer is still active while nothing is consumed.
        let mut tree = BPlusTree::new();
        for id in 1..=400u32 {
            tree.insert(id, m3u_item("http://example.com/live/user/pass/1.ts"));
        }
        tree.store(&m3u_path).expect("m3u playlist should persist");

        let mut iterator = M3uPlaylistIterator::new(&app_config, &target, &ProxyUserCredentials::default())
            .await
            .expect("iterator should open");
        assert!(iterator.next().await.is_some_and(|entry| entry.is_ok()));

        let mut write = Box::pin(app_config.file_locks.write_lock(&m3u_path));
        assert!(poll!(&mut write).is_pending(), "writer must wait while the iterator is alive");

        drop(iterator);
        let guard = timeout(Duration::from_secs(5), write)
            .await
            .expect("queued writer must complete once iterator and producer are gone");
        drop(guard);
        assert!(app_config.file_locks.try_write_lock(&m3u_path).await.is_ok(), "no read guard may be left behind");
    }

    fn ordered_item(id: u32, group: &str, item_type: PlaylistItemType) -> M3uPlaylistItem {
        let mut item = m3u_item(&format!("http://example.com/live/{id}.ts"));
        item.virtual_id = VirtualId::new(id);
        item.provider_id = id.to_string().intern();
        item.name = format!("ch{id}").intern();
        item.title = format!("ch{id}").intern();
        item.group = group.intern();
        item.item_type = item_type;
        item
    }

    fn order_test_user() -> ProxyUserCredentials {
        let mut user = ProxyUserCredentials::default();
        user.username = "alice".to_string();
        user.output_clusters = ClusterFlags::all();
        user
    }

    async fn order_test_setup(
        temp: &tempfile::TempDir,
        items: &[(u32, &str, PlaylistItemType)],
    ) -> (Arc<AppConfig>, ConfigTarget, ProxyUserCredentials) {
        let config = Config {
            storage_dir: temp.path().join("storage").to_string_lossy().into_owned(),
            user_config_dir: Some(temp.path().join("users").to_string_lossy().into_owned()),
            ..Config::default()
        };
        let app_config = Arc::new(app_config_from(config, empty_paths(), None));
        let target = target_with_output(
            "order-target",
            TargetOutput::M3u(M3uTargetOutput {
                filename: None,
                include_type_in_url: false,
                mask_redirect_url: false,
                filter: None,
            }),
        );
        let target_path = ensure_target_storage_path(&app_config.config.load(), &target.name)
            .await
            .expect("target storage should be created");
        let m3u_path = m3u_get_file_path_for_db(&target_path);
        std::fs::create_dir_all(m3u_path.parent().expect("parent dir")).expect("storage dir should be created");
        let mut tree = BPlusTree::new();
        for (id, group, item_type) in items {
            tree.insert(*id, ordered_item(*id, group, *item_type));
        }
        tree.store(&m3u_path).expect("m3u playlist should persist");
        (app_config, target, order_test_user())
    }

    async fn save_order_bouquet(app_config: &AppConfig, target: &ConfigTarget, bouquet: PlaylistBouquetDto) {
        save_user_bouquet(app_config, &target.name, "alice", &bouquet).await.expect("save bouquet");
    }

    fn live_order(order: UserCategoryOrder) -> PlaylistBouquetDto {
        PlaylistBouquetDto {
            m3u_order: Some(PlaylistClusterCategoryOrderDto { live: Some(order), ..Default::default() }),
            ..Default::default()
        }
    }

    async fn collect_ids(iterator: &mut M3uPlaylistIterator) -> Vec<(u32, bool)> {
        let mut ids = Vec::new();
        while let Some(entry) = iterator.next().await {
            let (item, has_next) = entry.expect("iterator entry");
            ids.push((item.virtual_id.get(), has_next));
        }
        ids
    }

    async fn collect_ordered_ids(
        app_config: &AppConfig,
        target: &ConfigTarget,
        user: &ProxyUserCredentials,
    ) -> Vec<(u32, bool)> {
        let mut iterator =
            M3uPlaylistIterator::new_inner(app_config, target, user, true).await.expect("ordered iterator should open");
        collect_ids(&mut iterator).await
    }

    async fn collect_text_titles(
        app_config: &AppConfig,
        target: &ConfigTarget,
        user: &ProxyUserCredentials,
    ) -> Vec<String> {
        let mut iterator =
            M3uPlaylistM3uTextIterator::new(app_config, target, user, None).await.expect("text iterator should open");
        let mut titles = Vec::new();
        while let Some(line) = iterator.next().await {
            let line = line.expect("text line");
            let first_line = line.lines().next().unwrap_or_default();
            if first_line.starts_with("#EXTINF") {
                titles.push(first_line.rsplit(',').next().unwrap_or_default().trim().to_string());
            }
        }
        titles
    }

    #[tokio::test]
    async fn m3u_text_output_follows_asc_desc_and_custom_order() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let items: [(u32, &str, PlaylistItemType); 5] = [
            (1, "b", PlaylistItemType::Live),
            (2, "d", PlaylistItemType::Live),
            (3, "C", PlaylistItemType::Live),
            (4, "A", PlaylistItemType::Live),
            (5, "b", PlaylistItemType::Live),
        ];
        let (app_config, target, user) = order_test_setup(&temp, &items).await;

        // Without a stored order the text output is the provider sequence of today.
        assert_eq!(
            collect_ordered_ids(&app_config, &target, &user).await,
            [(1, true), (2, true), (3, true), (4, true), (5, false)]
        );
        assert_eq!(collect_text_titles(&app_config, &target, &user).await, ["ch1", "ch2", "ch3", "ch4", "ch5"]);

        save_order_bouquet(&app_config, &target, live_order(UserCategoryOrder::Asc)).await;
        assert_eq!(
            collect_ordered_ids(&app_config, &target, &user).await,
            [(4, true), (1, true), (5, true), (3, true), (2, false)]
        );
        assert_eq!(collect_text_titles(&app_config, &target, &user).await, ["ch4", "ch1", "ch5", "ch3", "ch2"]);

        save_order_bouquet(&app_config, &target, live_order(UserCategoryOrder::Desc)).await;
        assert_eq!(
            collect_ordered_ids(&app_config, &target, &user).await,
            [(2, true), (3, true), (1, true), (5, true), (4, false)]
        );

        // Custom: the listed group first, unlisted groups after it in provider order.
        save_order_bouquet(&app_config, &target, live_order(UserCategoryOrder::Custom(vec!["C".to_string()]))).await;
        assert_eq!(
            collect_ordered_ids(&app_config, &target, &user).await,
            [(3, true), (1, true), (5, true), (2, true), (4, false)]
        );
    }

    #[tokio::test]
    async fn m3u_order_sorts_the_groups_of_all_item_types() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let items: [(u32, &str, PlaylistItemType); 5] = [
            (1, "Z", PlaylistItemType::Live),
            (2, "M", PlaylistItemType::Video),
            (3, "A", PlaylistItemType::Live),
            (4, "B", PlaylistItemType::Video),
            (5, "Z", PlaylistItemType::Live),
        ];
        let (app_config, target, user) = order_test_setup(&temp, &items).await;
        save_order_bouquet(&app_config, &target, live_order(UserCategoryOrder::Asc)).await;

        assert_eq!(
            collect_ordered_ids(&app_config, &target, &user).await,
            [(3, true), (4, true), (2, true), (1, true), (5, false)]
        );
    }

    #[tokio::test]
    async fn m3u_plain_iterator_keeps_provider_order_with_a_stored_m3u_order() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let items: [(u32, &str, PlaylistItemType); 3] =
            [(1, "b", PlaylistItemType::Live), (2, "A", PlaylistItemType::Live), (3, "b", PlaylistItemType::Live)];
        let (app_config, target, user) = order_test_setup(&temp, &items).await;
        save_order_bouquet(&app_config, &target, live_order(UserCategoryOrder::Asc)).await;

        let mut plain =
            M3uPlaylistIterator::new(&app_config, &target, &user).await.expect("plain iterator should open");
        assert_eq!(collect_ids(&mut plain).await, [(1, true), (2, true), (3, false)]);
        assert_eq!(collect_ordered_ids(&app_config, &target, &user).await, [(2, true), (1, true), (3, false)]);
    }

    #[tokio::test]
    async fn m3u_order_combined_with_user_filter_keeps_order_and_has_next() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let items: [(u32, &str, PlaylistItemType); 4] = [
            (1, "Z", PlaylistItemType::Live),
            (2, "M", PlaylistItemType::Live),
            (3, "A", PlaylistItemType::Live),
            (4, "Z", PlaylistItemType::Live),
        ];
        let (app_config, target, user) = order_test_setup(&temp, &items).await;
        save_order_bouquet(
            &app_config,
            &target,
            PlaylistBouquetDto {
                m3u: Some(PlaylistClusterBouquetDto {
                    live: Some(vec!["Z".to_string(), "A".to_string()]),
                    ..Default::default()
                }),
                m3u_order: Some(PlaylistClusterCategoryOrderDto {
                    live: Some(UserCategoryOrder::Asc),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await;

        assert_eq!(collect_ordered_ids(&app_config, &target, &user).await, [(3, true), (1, true), (4, false)]);
        assert_eq!(collect_text_titles(&app_config, &target, &user).await, ["ch3", "ch1", "ch4"]);
    }

    #[tokio::test]
    async fn m3u_order_falls_back_to_provider_order_when_the_file_is_unreadable() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let items: [(u32, &str, PlaylistItemType); 2] =
            [(1, "b", PlaylistItemType::Live), (2, "A", PlaylistItemType::Live)];
        let (app_config, target, user) = order_test_setup(&temp, &items).await;
        save_order_bouquet(&app_config, &target, live_order(UserCategoryOrder::Asc)).await;
        assert_eq!(collect_ordered_ids(&app_config, &target, &user).await, [(2, true), (1, false)]);

        let order_path = temp.path().join("users").join("alice").join("m3u_category_order.json");
        tokio::fs::write(&order_path, "{broken").await.expect("corrupt order file");
        assert_eq!(collect_ordered_ids(&app_config, &target, &user).await, [(1, true), (2, false)]);
    }
}
