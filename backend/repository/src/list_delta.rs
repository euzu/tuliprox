//! Answers a list request with the changes since the last download of the client.

use crate::{
    get_file_path_for_db_index,
    list_state::{digest, Changes, Digest, Header, ListState, Published, Revision},
    playlist_mem_cache::is_cluster_order_eligible,
    visit_xtream_cluster_entries, xtream_get_file_path, xtream_get_storage_path, xtream_item_json,
    xtream_playlist_iterator::XtreamItemFilter,
    BPlusTreeQuery, SortedIndexIterator, XtreamPlaylistJsonIterator,
};
use futures::{Stream, StreamExt};
use log::{error, warn};
use shared::{
    error::TuliproxError,
    foundation::ValueProvider,
    model::{
        ItemField, PlaylistItem, PlaylistItemType, PlaylistItemTypeSet, StreamProperties, XtreamCluster,
        XtreamMappingFlagsSet, XtreamMappingOptions, XtreamPlaylistItem,
    },
};
use std::{
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use strum::IntoEnumIterator;
use tokio::{sync::mpsc, task};
use tokio_stream::wrappers::ReceiverStream;
use tuliprox_core::{
    model::{xtream_mapping_option_from_target_options, AppConfig, ConfigTarget, ProxyUserCredentials},
    utils::{FileReadGuard, FileWriteGuard},
};

const STATE_FILE_SUFFIX: &str = "changes";
/// A new release may write the entries differently, so a tag is only valid for the version that made it.
const RELEASE: &str = env!("CARGO_PKG_VERSION");

pub type ListDeltaBody = Pin<Box<dyn Stream<Item = Result<String, TuliproxError>> + Send>>;

/// The answer to a client that asked for the changes of a list.
pub enum ListDelta {
    /// The client has the current list.
    Unchanged { etag: String },
    /// Object with the changed items, the removed ids and, if it changed, the order.
    /// `base` is the tag of the client the changes start from.
    Changes { etag: String, base: String, body: ListDeltaBody },
    /// The client has to load the list again.
    Full { etag: String, entries: XtreamPlaylistJsonIterator },
}

fn feed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// The time of a list state and a keyed hash of everything around the items that decides what the client sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Tag {
    time: u64,
    check: u128,
}

impl Tag {
    fn new(key: &[u8; 32], revision: Revision, scope: &blake3::Hash) -> Self {
        let mut hasher = blake3::Hasher::new_keyed(key);
        hasher.update(&revision.id);
        hasher.update(scope.as_bytes());
        Self { time: revision.time, check: u128::from_be_bytes(digest(&hasher)) }
    }

    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (time, check) =
            text.strip_prefix("W/").unwrap_or(text).strip_prefix('"')?.strip_suffix('"')?.split_once('-')?;
        Some(Self { time: time.parse().ok()?, check: u128::from_str_radix(check, 16).ok()? })
    }
}

impl std::fmt::Display for Tag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "W/\"{}-{:032x}\"", self.time, self.check)
    }
}

/// Hash of the user, the settings and the filters behind a list.
///
/// The policies of the image hosts are left out. They follow the DNS and are filled while the list is written. A
/// client keeps the old link of an image when only the address of its host changed.
fn list_scope(
    target: &str,
    cluster: XtreamCluster,
    options: &XtreamMappingOptions,
    filter: &XtreamItemFilter,
) -> blake3::Hash {
    let XtreamMappingOptions {
        flags,
        force_redirect,
        reverse_item_types,
        resource_proxy_item_types,
        username,
        password,
        base_url,
        web_ui_request,
        encrypt_secret,
        resource_host_policies: _,
        sampled_container_extensions,
        default_container_extensions,
        replace_rating,
        signed_inputs,
    } = options;
    let mut hasher = blake3::Hasher::new();
    for text in [RELEASE, target, cluster.as_str(), username, password, base_url] {
        feed(&mut hasher, text.as_bytes());
    }
    // Only links for the web UI contain it. Without a configured secret it is a new one after every restart.
    if *web_ui_request {
        hasher.update(encrypt_secret);
    }
    hasher.update(&[flags.0, u8::from(*web_ui_request), u8::from(*replace_rating)]);
    for item_type in PlaylistItemType::iter() {
        hasher.update(&[
            u8::from(force_redirect.as_ref().is_some_and(|clusters| clusters.has_cluster(item_type))),
            u8::from(reverse_item_types.is_set(item_type)),
            u8::from(resource_proxy_item_types.is_set(item_type)),
        ]);
    }

    // Turning signing on changes the delivered lists, so a delta base from before the change
    // must not match: the signed names are part of the scope.
    let mut signed: Vec<_> = signed_inputs.iter().collect();
    signed.sort_unstable();
    hasher.update(&(signed.len() as u64).to_le_bytes());
    for input in signed {
        feed(&mut hasher, input.as_bytes());
    }
    let mut defaults: Vec<_> = default_container_extensions.iter().collect();
    defaults.sort_unstable();
    hasher.update(&(defaults.len() as u64).to_le_bytes());
    for (input, extension) in defaults {
        feed(&mut hasher, input.as_bytes());
        feed(&mut hasher, extension.as_bytes());
    }
    if cluster == XtreamCluster::Video {
        let mut sampled: Vec<_> = sampled_container_extensions.iter().collect();
        sampled.sort_unstable_by_key(|(input, _)| *input);
        for (input, extensions) in sampled {
            let mut extensions: Vec<_> = extensions.iter().collect();
            extensions.sort_unstable();
            feed(&mut hasher, input.as_bytes());
            hasher.update(&(extensions.len() as u64).to_le_bytes());
            for (id, extension) in extensions {
                hasher.update(&id.to_le_bytes());
                feed(&mut hasher, extension.as_bytes());
            }
        }
    }

    feed(&mut hasher, b"filters");
    if let Some(sources) = &filter.vod_sources {
        let mut members: Vec<_> = sources.members().collect();
        members.sort_unstable();
        hasher.update(&(members.len() as u64).to_le_bytes());
        for member in members {
            feed(&mut hasher, member.as_bytes());
        }
    }
    if let Some((is_whitelist, names)) = filter.bouquet_filter.as_ref().map(crate::UserBouquetFilter::rule) {
        hasher.update(&[1, u8::from(is_whitelist)]);
        hasher.update(&(names.len() as u64).to_le_bytes());
        for name in names {
            feed(&mut hasher, name.as_bytes());
        }
    }
    if let Some(user_filter) = &filter.user_filter {
        hasher.update(&[2]);
        feed(&mut hasher, user_filter.to_string().as_bytes());
    }
    hasher.finalize()
}

/// Options that leave the values of an item as they are stored.
fn plain_options() -> XtreamMappingOptions {
    XtreamMappingOptions {
        flags: XtreamMappingFlagsSet::new(),
        force_redirect: None,
        reverse_item_types: PlaylistItemTypeSet::empty(),
        resource_proxy_item_types: PlaylistItemTypeSet::empty(),
        username: String::new(),
        password: String::new(),
        base_url: String::new(),
        web_ui_request: false,
        encrypt_secret: [0; 16],
        resource_host_policies: Arc::default(),
        sampled_container_extensions: Arc::default(),
        default_container_extensions: Arc::default(),
        replace_rating: false,
        signed_inputs: Arc::default(),
    }
}

/// Hash of everything in an item that a client sees or a user filter reads, except its number.
///
/// Not the stored item as a whole: it also holds times of internal checks, and those would report an item as
/// changed after every check.
fn item_digest(mut item: XtreamPlaylistItem, options: &XtreamMappingOptions) -> io::Result<Digest> {
    let mut hasher = blake3::Hasher::new();
    item.channel_no = 0;
    serde_json::to_writer(&mut hasher, &item.to_document(options))?;
    // The document holds links to the images. The links stay the same when an image is replaced.
    item.visit_resource_urls(|url| feed(&mut hasher, url.as_bytes()));
    hasher.update(&item.provider_id.to_le_bytes());
    // The document replaces an unknown container with a default that depends on the input.
    let container = item.additional_properties.as_ref().and_then(StreamProperties::get_container_extension);
    feed(&mut hasher, container.as_deref().unwrap_or_default().as_bytes());
    let rating = item.additional_properties.as_ref().and_then(StreamProperties::get_effective_rating);
    hasher.update(&rating.unwrap_or(-1.0).to_le_bytes());
    let item = PlaylistItem::from(&item);
    let values = ValueProvider { pli: &item, match_as_ascii: false };
    for field in ItemField::iter().filter(|field| *field != ItemField::Chno) {
        match values.get_filter_value(field) {
            Some(value) => feed(&mut hasher, value.as_bytes()),
            None => feed(&mut hasher, b"\0none"),
        }
    }
    Ok(digest(&hasher))
}

struct ListFiles {
    state: PathBuf,
    database: PathBuf,
    index: PathBuf,
    cluster: XtreamCluster,
}

impl ListFiles {
    fn read_published(&self) -> Result<Published, TuliproxError> {
        let options = plain_options();
        let mut published = Published::default();
        let mut order = blake3::Hasher::new();
        let mut failure = None;
        visit_xtream_cluster_entries(&self.database, &self.index, self.cluster, |id, item| {
            if !is_cluster_order_eligible(self.cluster, item.item_type) {
                return true;
            }
            order.update(&id.to_le_bytes());
            order.update(&item.channel_no.to_le_bytes());
            match item_digest(item, &options) {
                Ok(digest) => published.items.push((id, digest)),
                Err(error) => failure = Some(error),
            }
            failure.is_none()
        })?;
        if let Some(error) = failure {
            return Err(state_error(&self.state, &error));
        }
        published.order = digest(&order);
        Ok(published)
    }

    /// Compares the state with the playlist if the playlist was written since, and decides on the answer.
    /// The caller holds the locks of both files.
    fn plan(
        &self,
        scope: &blake3::Hash,
        tags: &[Tag],
        order_matters: bool,
        now_ms: u64,
    ) -> Result<Plan, TuliproxError> {
        let query = BPlusTreeQuery::<u32, XtreamPlaylistItem>::try_new(&self.database)
            .map_err(|error| state_error(&self.database, &error))?;
        let database = query.snapshot_identity();
        // Without a usable index the list is delivered in the order of the ids.
        let has_index = SortedIndexIterator::<u32, XtreamPlaylistItem, u32>::open(query, &self.index).is_ok();
        let scope = &blake3::keyed_hash(scope.as_bytes(), &[u8::from(has_index)]);
        let known = Header::load(&self.state).ok().filter(|header| header.database == database);
        if let Some(tag) =
            known.map(|header| Tag::new(&header.key, header.revision, scope)).filter(|tag| tags.contains(tag))
        {
            return Ok(Plan { tag, action: Action::Unchanged });
        }

        let previous = match ListState::load(&self.state) {
            Ok(state) => Some(state),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                warn!(
                    "Starting over with the changes of a list, clients load it again: {}",
                    state_error(&self.state, &error)
                );
                None
            }
        };
        let state = match previous {
            Some(state) if state.header.database == database => state,
            previous => {
                let mut published = self.read_published()?;
                published.database = database;
                let mut state = ListState::advance(previous, published, now_ms);
                state.store(&self.state).map_err(|error| state_error(&self.state, &error))?;
                state
            }
        };

        let tag_of = |revision| Tag::new(&state.header.key, revision, scope);
        let current = tag_of(state.header.revision);
        let known = tags.iter().find(|tag| state.revision_at(tag.time).map(tag_of) == Some(**tag));
        let action = match known.and_then(|tag| Some((*tag, state.changes_since(tag.time)?))) {
            Some((base, _)) if base == current => Action::Unchanged,
            Some((base, changes))
                if !(order_matters && changes.has_new_order)
                    && (changes.changed.len() + changes.removed.len()) * 3 <= state.len() =>
            {
                Action::Changes { base, changes }
            }
            _ => Action::Full,
        };
        Ok(Plan { tag: current, action })
    }

    /// Sends the changed items this user sees, then the rest of the answer.
    fn send_changes(
        &self,
        changes: Changes,
        filter: &XtreamItemFilter,
        sender: &mpsc::Sender<Result<Part, TuliproxError>>,
    ) -> Result<(), TuliproxError> {
        let Changes { changed, mut removed, has_new_order } = changes;
        // A changed item can pass the filter for the first time. The client does not know its place then.
        let has_filter =
            filter.vod_sources.is_some() || filter.bouquet_filter.is_some() || filter.user_filter.is_some();
        let has_new_order = has_new_order || (has_filter && !changed.is_empty());
        let mut is_visible = vec![false; changed.len()];
        let mut order = Vec::new();
        let mut is_open = true;
        visit_xtream_cluster_entries(&self.database, &self.index, self.cluster, |id, item| {
            if !filter.matches(&item) {
                return true;
            }
            if has_new_order {
                order.push((id, item.channel_no));
            }
            if let Ok(position) = changed.binary_search(&id) {
                is_visible[position] = true;
                is_open = sender.blocking_send(Ok(Part::Item(Box::new(item)))).is_ok();
            }
            is_open
        })?;
        // An item that changed and is hidden now may have been visible before.
        removed.extend(changed.iter().zip(is_visible).filter(|(_, is_visible)| !is_visible).map(|(id, _)| *id));
        let _ = sender.blocking_send(Ok(Part::Rest { removed, order: has_new_order.then_some(order) }));
        Ok(())
    }
}

fn state_error(path: &Path, error: &io::Error) -> TuliproxError {
    TuliproxError::RepositoryXtream(format!("Cannot read or write {}: {error}", path.display()))
}

struct Plan {
    tag: Tag,
    action: Action,
}

enum Action {
    Unchanged,
    Changes { base: Tag, changes: Changes },
    Full,
}

enum Part {
    Item(Box<XtreamPlaylistItem>),
    Rest { removed: Vec<u32>, order: Option<Vec<(u32, u32)>> },
}

fn rest_json(removed: &[u32], order: Option<&[(u32, u32)]>) -> serde_json::Result<String> {
    let mut json = format!("],\"removed\":{}", serde_json::to_string(removed)?);
    if let Some(order) = order {
        json.push_str(",\"order\":");
        json.push_str(&serde_json::to_string(order)?);
    }
    json.push('}');
    Ok(json)
}

fn changes_body(
    parts: mpsc::Receiver<Result<Part, TuliproxError>>,
    options: Arc<XtreamMappingOptions>,
) -> ListDeltaBody {
    let parts = ReceiverStream::new(parts).enumerate().then(move |(index, part)| {
        let options = Arc::clone(&options);
        async move {
            match part? {
                Part::Item(item) => {
                    let json = xtream_item_json(&item, &options).await?;
                    Ok(if index == 0 { json } else { format!(",{json}") })
                }
                Part::Rest { removed, order } => rest_json(&removed, order.as_deref())
                    .map_err(|error| TuliproxError::RepositoryXtream(error.to_string())),
            }
        }
    });
    Box::pin(futures::stream::once(async { Ok(String::from("{\"changed\":[")) }).chain(parts))
}

/// Answers a request for the changes of one whole list. `known_tags` is the `If-None-Match` header.
///
/// `None` means that this list has no delta right now and is to be delivered as usual. The caller leaves out live
/// lists with replay channels and lists with recordings, because they depend on more than the playlist.
pub async fn xtream_list_delta(
    cluster: XtreamCluster,
    app_config: &Arc<AppConfig>,
    target: &ConfigTarget,
    user: &ProxyUserCredentials,
    known_tags: Option<&str>,
) -> Option<ListDelta> {
    match try_list_delta(cluster, app_config, target, user, known_tags).await {
        Ok(answer) => answer,
        Err(error) => {
            error!("Cannot calculate the changes of the {cluster} list of {}: {error}", target.name);
            None
        }
    }
}

async fn try_list_delta(
    cluster: XtreamCluster,
    app_config: &Arc<AppConfig>,
    target: &ConfigTarget,
    user: &ProxyUserCredentials,
    known_tags: Option<&str>,
) -> Result<Option<ListDelta>, TuliproxError> {
    let Some(output) = target.get_xtream_output() else { return Ok(None) };
    let Some(storage) = xtream_get_storage_path(&app_config.config.load(), &target.name) else { return Ok(None) };
    // The tag describes exactly these options and this filter, so the answer uses the same ones.
    let options = Arc::new(xtream_mapping_option_from_target_options(
        target,
        output,
        app_config,
        user,
        app_config.get_encrypt_secret(),
    )?);
    let Some(filter) = XtreamItemFilter::new(app_config, target, cluster, None, user).await else { return Ok(None) };
    let filter = Arc::new(filter);
    let database = xtream_get_file_path(&storage, cluster);
    let files = Arc::new(ListFiles {
        state: database.with_extension(STATE_FILE_SUFFIX),
        index: get_file_path_for_db_index(&database),
        database,
        cluster,
    });
    let scope = list_scope(&target.name, cluster, &options, &filter);
    let tags: Vec<Tag> = known_tags.unwrap_or_default().split(',').filter_map(Tag::parse).collect();
    let order_matters = filter.user_filter.as_ref().is_some_and(|filter| filter.reads_field(ItemField::Chno));

    // The locks go into the task, it finishes its write even when the client is gone.
    let state_lock: FileWriteGuard = app_config.file_locks.write_lock(&files.state).await;
    let database_lock: FileReadGuard = app_config.file_locks.read_lock(&files.database).await;
    let planned = task::spawn_blocking({
        let files = Arc::clone(&files);
        move || {
            let _state_lock = state_lock;
            if !files.database.exists() {
                return Ok(None);
            }
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
            let now = u64::try_from(now).unwrap_or(u64::MAX);
            files.plan(&scope, &tags, order_matters, now).map(|plan| Some((plan, database_lock)))
        }
    })
    .await
    .map_err(|error| TuliproxError::RepositoryXtream(error.to_string()))??;
    let Some((Plan { tag, action }, database_lock)) = planned else { return Ok(None) };

    let etag = tag.to_string();
    Ok(Some(match action {
        Action::Unchanged => ListDelta::Unchanged { etag },
        Action::Full => {
            // The list keeps the lock of the comparison. An item that is added and removed again in between would
            // stay with the client forever.
            let entries =
                XtreamPlaylistJsonIterator::from_disk(app_config, target, filter, options, database_lock).await?;
            ListDelta::Full { etag, entries }
        }
        Action::Changes { base, changes } => {
            let (sender, receiver) = mpsc::channel(256);
            task::spawn_blocking(move || {
                let _database_lock = database_lock;
                if let Err(error) = files.send_changes(changes, &filter, &sender) {
                    let _ = sender.blocking_send(Err(error));
                }
            });
            ListDelta::Changes { etag, base: base.to_string(), body: changes_body(receiver, options) }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_secret_only_counts_for_links_of_the_web_ui() {
        let filter = XtreamItemFilter {
            cluster: XtreamCluster::Video,
            category_id: None,
            bouquet_filter: None,
            vod_sources: None,
            user_filter: None,
        };
        let scope = |web_ui_request, encrypt_secret| {
            let options = XtreamMappingOptions { web_ui_request, encrypt_secret, ..plain_options() };
            list_scope("target", XtreamCluster::Video, &options, &filter)
        };
        assert_eq!(scope(false, [1; 16]), scope(false, [2; 16]), "a player keeps its tag after a restart");
        assert_ne!(scope(true, [1; 16]), scope(true, [2; 16]));
    }

    #[test]
    fn the_proxy_mode_counts_in_the_scope() {
        let filter = XtreamItemFilter {
            cluster: XtreamCluster::Live,
            category_id: None,
            bouquet_filter: None,
            vod_sources: None,
            user_filter: None,
        };
        let redirect = plain_options();
        let mut reverse = plain_options();
        reverse.reverse_item_types.insert(PlaylistItemType::Live);
        assert_ne!(
            list_scope("target", XtreamCluster::Live, &redirect, &filter),
            list_scope("target", XtreamCluster::Live, &reverse, &filter),
            "a delta base from the other mode must not match"
        );
    }
}
