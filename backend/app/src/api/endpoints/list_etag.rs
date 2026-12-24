use crate::model::{ApiProxyConfig, AppConfig, Config, FailoverOverrides, SourcesConfig};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use rand::RngExt;
use shared::model::{ConfigPaths, TargetType, XtreamCluster};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tuliprox_repository::{bplustree::wal_path, get_file_path_for_db_index, get_user_storage_path};

/// A file stamped less than this long ago may still change inside one clock
/// tick, so a list read from it gets no tag.
const RECENT_FILE_WINDOW: Duration = Duration::from_secs(2);
const CACHE_CONTROL_VALUE: &str = "private, no-cache";
/// Delta encoding as in RFC 3229: the client names the deltas it accepts, the answer the one it holds.
pub(crate) const HEADER_ACCEPT_DELTA: &str = "a-im";
pub(crate) const HEADER_DELTA: &str = "im";
pub(crate) const HEADER_DELTA_BASE: &str = "delta-base";
const ITEM_DELTA: &str = "item-delta";

/// Random key of every fingerprint, new with each start. It keeps the password in the tag from being guessed
/// offline. A restart invalidates all tags,
/// so no client keeps a stale one across an update of the program.
fn process_seed() -> &'static [u8; 32] {
    static SEED: OnceLock<[u8; 32]> = OnceLock::new();
    SEED.get_or_init(|| rand::rng().random())
}

/// Last seen configuration snapshots and the counter that rises on a change.
/// Holding the `Arc`s keeps an address from being reused by a later snapshot.
#[derive(Default)]
struct ConfigEpoch {
    config: Option<Arc<Config>>,
    sources: Option<Arc<SourcesConfig>>,
    api_proxy: Option<Arc<ApiProxyConfig>>,
    paths: Option<Arc<ConfigPaths>>,
    failover: Option<Arc<FailoverOverrides>>,
    counter: u64,
}

/// Configuration epoch tracker kept on the application state.
#[derive(Default)]
pub(crate) struct ListEtagState {
    epoch: Mutex<ConfigEpoch>,
}

impl ListEtagState {
    /// The current epoch: the counter rises when one of the watched
    /// snapshots is replaced, and stays put while they are unchanged.
    pub(crate) fn epoch(&self, app_config: &AppConfig) -> u64 {
        let config = app_config.config.load_full();
        let sources = app_config.sources.load_full();
        let api_proxy = app_config.api_proxy.load_full();
        let paths = app_config.paths.load_full();
        let failover = app_config.failover.load_full();
        let mut epoch = self.epoch.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = !same_arc(epoch.config.as_ref(), &config)
            || !same_arc(epoch.sources.as_ref(), &sources)
            || !same_option_arc(epoch.api_proxy.as_ref(), api_proxy.as_ref())
            || !same_arc(epoch.paths.as_ref(), &paths)
            || !same_arc(epoch.failover.as_ref(), &failover);
        // The first sight of the snapshots keeps the counter at zero.
        if changed && epoch.config.is_some() {
            epoch.counter = epoch.counter.saturating_add(1);
        }
        epoch.config = Some(config);
        epoch.sources = Some(sources);
        epoch.api_proxy = api_proxy;
        epoch.paths = Some(paths);
        epoch.failover = Some(failover);
        epoch.counter
    }
}

fn same_arc<T>(seen: Option<&Arc<T>>, current: &Arc<T>) -> bool { seen.is_some_and(|held| Arc::ptr_eq(held, current)) }

fn same_option_arc<T>(seen: Option<&Arc<T>>, current: Option<&Arc<T>>) -> bool {
    match (seen, current) {
        (Some(held), Some(now)) => Arc::ptr_eq(held, now),
        (None, None) => true,
        _ => false,
    }
}

/// Whether one entry of `A-IM` names the delta of a list. A quality of zero refuses it.
fn accepts_item_delta(entry: &str) -> bool {
    let mut parts = entry.split(';').map(str::trim);
    parts.next().is_some_and(|method| method.eq_ignore_ascii_case(ITEM_DELTA))
        && !parts.filter_map(|parameter| parameter.split_once('=')).any(|(name, value)| {
            name.trim().eq_ignore_ascii_case("q") && value.trim().parse::<f32>().is_ok_and(|quality| quality <= 0.0)
        })
}

/// What one list request brings along for its tag.
///
/// Create it before the user and the target are looked up. When the configuration is replaced in between, the
/// list of the old target then carries the old epoch and is loaded again. Reading the epoch later would give
/// that old list the tag of the new configuration, and the client would keep it.
pub(crate) struct ListRequest<'a> {
    epoch: u64,
    /// Headers of a request that may be answered with `304`, so not of a `POST`.
    conditional: Option<&'a HeaderMap>,
}

impl<'a> ListRequest<'a> {
    pub(crate) fn new(state: &ListEtagState, app_config: &AppConfig, conditional: Option<&'a HeaderMap>) -> Self {
        Self { epoch: state.epoch(app_config), conditional }
    }

    /// Whether the client has the list with this tag already.
    pub(crate) fn is_unchanged(&self, etag: &str) -> bool {
        self.conditional.is_some_and(|headers| if_none_match_matches(headers, etag))
    }

    /// The tags of the client, when it accepts a delta of the list. They are empty on its first download.
    pub(crate) fn delta_tags(&self) -> Option<String> {
        let headers = self.conditional?;
        let accepts_delta =
            joined_header(headers, &HeaderName::from_static(HEADER_ACCEPT_DELTA)).split(',').any(accepts_item_delta);
        let tags = joined_header(headers, &header::IF_NONE_MATCH);
        // `*` asks only whether the list exists, that is no base for a delta.
        (accepts_delta && !tags.split(',').any(|tag| tag.trim() == "*")).then_some(tags)
    }
}

/// Everything around the files that decides what one list body contains.
pub(crate) struct ListFingerprint<'a> {
    pub endpoint: &'a str,
    pub action: &'a str,
    pub target: &'a str,
    pub username: &'a str,
    pub password: &'a str,
    pub category_id: Option<u32>,
    pub content_type: &'a str,
    pub output: &'a str,
    /// The effective proxy mode of the request user; the list URLs depend on it.
    pub proxy: &'a str,
    /// Generation of the sampled container extensions, `0` for a list that does not use them.
    pub sampled_extensions: u64,
    /// Generation of the icon host verdicts the list was rendered with, `0` for a list that
    /// does not classify icon hosts.
    pub icon_verdicts: u64,
}

fn feed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn feed_str(hasher: &mut blake3::Hasher, text: &str) { feed(hasher, text.as_bytes()); }

/// The weak tag of one list, or `None` when no tag may be sent: the primary
/// file is missing, a file changed just now, or a file cannot be read.
/// Take the fingerprint before the first read of the content it describes.
pub(crate) async fn fingerprint(
    request: &ListRequest<'_>,
    ctx: &ListFingerprint<'_>,
    files: &[PathBuf],
    primary: &Path,
) -> Option<String> {
    fingerprint_at(request.epoch, ctx, files, primary, SystemTime::now()).await
}

async fn fingerprint_at(
    epoch: u64,
    ctx: &ListFingerprint<'_>,
    files: &[PathBuf],
    primary: &Path,
    now: SystemTime,
) -> Option<String> {
    let mut hasher = blake3::Hasher::new_keyed(process_seed());
    hasher.update(&epoch.to_be_bytes());
    feed_str(&mut hasher, ctx.endpoint);
    feed_str(&mut hasher, ctx.action);
    feed_str(&mut hasher, ctx.target);
    feed_str(&mut hasher, ctx.username);
    feed_str(&mut hasher, ctx.password);
    hasher.update(&[u8::from(ctx.category_id.is_some())]);
    hasher.update(&ctx.category_id.unwrap_or_default().to_be_bytes());
    hasher.update(&ctx.sampled_extensions.to_be_bytes());
    hasher.update(&ctx.icon_verdicts.to_be_bytes());
    feed_str(&mut hasher, ctx.content_type);
    feed_str(&mut hasher, ctx.output);
    feed_str(&mut hasher, ctx.proxy);

    let mut primary_seen = false;
    for path in files {
        feed_str(&mut hasher, &path.to_string_lossy());
        match readable_metadata(path).await {
            Ok(metadata) => {
                if path == primary {
                    primary_seen = true;
                }
                hasher.update(b"present");
                hasher.update(&metadata.len().to_be_bytes());
                stamp_instant(&mut hasher, &metadata, now)?;
                #[cfg(unix)]
                hasher.update(&std::os::unix::fs::MetadataExt::ino(&metadata).to_be_bytes());
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                hasher.update(b"missing");
            }
            Err(_) => return None,
        }
    }
    primary_seen.then(|| format!("W/\"{}\"", hasher.finalize().to_hex()))
}

/// The metadata of a file that can be opened. A list built while one of its files is unreadable is a fallback,
/// and the stamps stay the same once the file can be read again, so such a list must not get a tag.
#[cfg(not(windows))]
async fn readable_metadata(path: &Path) -> std::io::Result<std::fs::Metadata> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || std::fs::File::open(path)?.metadata()).await?
}

/// On Windows the file is opened with read access under full sharing, so a denied read refuses
/// the tag while a concurrent replacement of the file still succeeds.
#[cfg(windows)]
async fn readable_metadata(path: &Path) -> std::io::Result<std::fs::Metadata> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE};
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(&path)?
            .metadata()
    })
    .await?
}

/// Feeds the modification time in nanoseconds into the hash. A file changed
/// less than the recent window ago (or in the future) refuses the tag.
fn stamp_instant(hasher: &mut blake3::Hasher, metadata: &std::fs::Metadata, now: SystemTime) -> Option<()> {
    let modified = metadata.modified().ok()?;
    match now.duration_since(modified) {
        Ok(age) if age >= RECENT_FILE_WINDOW => {}
        _ => return None,
    }
    let stamp = modified.duration_since(UNIX_EPOCH).ok()?;
    hasher.update(&stamp.as_secs().to_be_bytes());
    hasher.update(&stamp.subsec_nanos().to_be_bytes());
    Some(())
}

/// The database file with its sorted index and write-ahead log.
pub(crate) fn database_files(database: &Path) -> [PathBuf; 3] {
    [database.to_path_buf(), get_file_path_for_db_index(database), wal_path(database)]
}

/// The bouquet files of one user and output: the blacklist file and the
/// whitelist file of the cluster. A missing user directory reads as no
/// files, which matches the missing bouquet of the reader.
pub(crate) fn bouquet_files(
    app_config: &AppConfig,
    username: &str,
    target: TargetType,
    cluster: XtreamCluster,
) -> Vec<PathBuf> {
    let config = app_config.config.load();
    let Some(storage_path) = get_user_storage_path(&config, username) else {
        return Vec::new();
    };
    vec![
        tuliprox_repository::user_get_blacklist_path(&storage_path, target),
        tuliprox_repository::user_get_whitelist_path(&storage_path, target, cluster),
    ]
}

/// The category order file of one user and output, when the user has a storage path.
pub(crate) fn category_order_file(app_config: &AppConfig, username: &str, target: TargetType) -> Option<PathBuf> {
    let config = app_config.config.load();
    get_user_storage_path(&config, username)
        .map(|storage_path| tuliprox_repository::user_get_category_order_path(&storage_path, target))
}

/// The opaque part of one entity tag: the weak prefix and the quotes removed.
fn opaque_tag(item: &str) -> Option<String> {
    let trimmed = item.trim();
    let body = trimmed.strip_prefix("W/").unwrap_or(trimmed);
    if let Some(inner) = body.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')) {
        return Some(inner.to_string());
    }
    (!body.is_empty() && !body.contains('"')).then(|| body.to_string())
}

/// All values of a header in one line. A client may send it more than once.
fn joined_header(headers: &HeaderMap, name: &HeaderName) -> String {
    headers.get_all(name).iter().filter_map(|value| value.to_str().ok()).collect::<Vec<_>>().join(", ")
}

/// Whether `If-None-Match` in the request matches the current tag under the
/// weak comparison. Lists, `*`, and a weak prefix on either side are allowed.
fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> bool {
    let combined = joined_header(headers, &header::IF_NONE_MATCH);
    if combined.is_empty() {
        return false;
    }
    let Some(current) = opaque_tag(etag) else {
        return false;
    };
    for part in tuliprox_repository::sync_repository::split_etag_list(&combined) {
        let item = part.trim();
        if item == "*" {
            return true;
        }
        if opaque_tag(item).as_deref() == Some(current.as_str()) {
            return true;
        }
    }
    false
}

fn etag_header_value(etag: &str) -> HeaderValue {
    HeaderValue::from_str(etag).unwrap_or_else(|_| HeaderValue::from_static("W/\"\""))
}

/// Adds the tag and the cache rule of a list answer to response headers.
pub(crate) fn insert_list_headers(headers: &mut HeaderMap, etag: &str) {
    headers.insert(header::ETAG, etag_header_value(etag));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(CACHE_CONTROL_VALUE));
}

/// The `226` answer with the changes of a list. A cache must not mistake it for the list itself.
pub(crate) fn delta_response(etag: &str, base: &str, body: axum::body::Body) -> axum::response::Response {
    let mut response = axum::response::Response::new(body);
    *response.status_mut() = StatusCode::IM_USED;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(HeaderName::from_static(HEADER_DELTA), HeaderValue::from_static(ITEM_DELTA));
    headers.insert(HeaderName::from_static(HEADER_DELTA_BASE), etag_header_value(base));
    headers.insert(header::ETAG, etag_header_value(etag));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    response
}

/// The `304` answer of an unchanged list: no body, with the headers the
/// `200` answer of the same list carries.
pub(crate) fn not_modified_response(
    etag: &str,
    content_type: Option<&str>,
    player_api_path: Option<&str>,
) -> axum::response::Response {
    let mut response = axum::response::Response::new(axum::body::Body::empty());
    *response.status_mut() = StatusCode::NOT_MODIFIED;
    if let Some(content_type) = content_type {
        if let Ok(value) = HeaderValue::from_str(content_type) {
            response.headers_mut().insert(header::CONTENT_TYPE, value);
        }
    }
    if let Some(path) = player_api_path {
        if let Ok(value) = HeaderValue::from_str(path) {
            response
                .headers_mut()
                .insert(HeaderName::from_static(shared::model::HEADER_TULIPROX_PLAYER_API_PATH), value);
        }
    }
    insert_list_headers(response.headers_mut(), etag);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::model::create_test_app_state;
    use std::time::Duration;

    #[tokio::test]
    async fn a_delta_needs_an_accepted_format_and_real_tags() {
        let app_state = create_test_app_state(Config::default());
        let tags = |accept: &'static str, tag: &'static str| {
            let headers = HeaderMap::from_iter([
                (HeaderName::from_static(HEADER_ACCEPT_DELTA), HeaderValue::from_static(accept)),
                (header::IF_NONE_MATCH, HeaderValue::from_static(tag)),
            ]);
            ListRequest::new(&app_state.list_etag, &app_state.app_config, Some(&headers)).delta_tags()
        };
        for accept in ["item-delta", "gzip, Item-Delta;q=0.5", "item-delta; q=1"] {
            assert_eq!(tags(accept, "\"1-a\"").as_deref(), Some("\"1-a\""), "{accept}");
        }
        for accept in ["gzip", "item-delta;q=0", "item-delta; Q=0.000"] {
            assert_eq!(tags(accept, "\"1-a\""), None, "{accept}");
        }
        assert_eq!(tags("item-delta", "*"), None, "the usual answer handles the wildcard");
    }

    fn test_fingerprint() -> ListFingerprint<'static> {
        ListFingerprint {
            endpoint: "test",
            action: "get_live_streams",
            target: "main",
            username: "alice",
            password: "pass",
            category_id: None,
            content_type: "",
            output: "",
            proxy: "redirect",
            sampled_extensions: 0,
            icon_verdicts: 0,
        }
    }

    fn headers_with(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_str(value).expect("header value"));
        headers
    }

    #[test]
    fn weak_comparison_accepts_lists_wildcard_and_quoted_commas() {
        let etag = "W/\"abc,123\"";
        assert!(if_none_match_matches(&headers_with("*"), etag));
        assert!(if_none_match_matches(&headers_with("\"other\", W/\"abc,123\""), etag));
        assert!(if_none_match_matches(&headers_with("\"abc,123\""), etag));
        assert!(!if_none_match_matches(&headers_with("\"abc\""), etag));
        assert!(!if_none_match_matches(&headers_with("garbage"), etag));
        assert!(!if_none_match_matches(&HeaderMap::new(), etag));
    }

    #[tokio::test]
    async fn fingerprint_is_stable_changes_with_content_and_refuses_recent_files() {
        let dir = tempfile::tempdir().expect("temp dir");
        let database = dir.path().join("live.db");
        std::fs::write(&database, "one").expect("write db");
        let files = database_files(&database).to_vec();
        let ctx = test_fingerprint();
        let modified = std::fs::metadata(&database).and_then(|metadata| metadata.modified()).expect("mtime");
        let later = modified + Duration::from_secs(60);

        let first = fingerprint_at(0, &ctx, &files, &database, later).await.expect("tag");
        assert!(first.starts_with("W/\"") && first.ends_with('"'));
        let repeated = fingerprint_at(0, &ctx, &files, &database, later).await.expect("tag");
        assert_eq!(first, repeated);

        let category = |category_id| ListFingerprint { category_id, ..test_fingerprint() };
        let highest = fingerprint_at(0, &category(Some(u32::MAX)), &files, &database, later).await.expect("tag");
        assert_ne!(first, highest, "no category is not the highest category");
        let lowest = fingerprint_at(0, &category(Some(0)), &files, &database, later).await.expect("tag");
        assert_ne!(first, lowest);
        let sampled = ListFingerprint { sampled_extensions: 1, ..test_fingerprint() };
        assert_ne!(first, fingerprint_at(0, &sampled, &files, &database, later).await.expect("tag"));
        let icons = ListFingerprint { icon_verdicts: 1, ..test_fingerprint() };
        assert_ne!(
            first,
            fingerprint_at(0, &icons, &files, &database, later).await.expect("tag"),
            "an expired icon host verdict is part of the tag"
        );
        let proxied = ListFingerprint { proxy: "reverse", ..test_fingerprint() };
        assert_ne!(
            first,
            fingerprint_at(0, &proxied, &files, &database, later).await.expect("tag"),
            "the proxy mode is part of the tag"
        );

        // Changed less than the recent window ago: no tag.
        let recent = fingerprint_at(0, &ctx, &files, &database, modified + Duration::from_secs(1)).await;
        assert_eq!(recent, None);

        std::fs::write(&database, "two-two").expect("rewrite db");
        let modified_again = std::fs::metadata(&database).and_then(|metadata| metadata.modified()).expect("mtime");
        let changed =
            fingerprint_at(0, &ctx, &files, &database, modified_again + Duration::from_secs(60)).await.expect("tag");
        assert_ne!(first, changed);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreadable_file_gets_no_tag() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp dir");
        let database = dir.path().join("live.db");
        let bouquet = dir.path().join("bouquet.json");
        std::fs::write(&database, "one").expect("write db");
        std::fs::write(&bouquet, "[]").expect("write bouquet");
        std::fs::set_permissions(&bouquet, std::fs::Permissions::from_mode(0o000)).expect("permissions");
        if std::fs::File::open(&bouquet).is_ok() {
            return; // Root reads every file.
        }
        let files = [database.clone(), bouquet];

        let later = SystemTime::now() + Duration::from_secs(60);
        assert_eq!(fingerprint_at(0, &test_fingerprint(), &files, &database, later).await, None);
    }

    #[tokio::test]
    async fn missing_primary_gets_no_tag() {
        let dir = tempfile::tempdir().expect("temp dir");
        let database = dir.path().join("missing.db");
        let files = database_files(&database).to_vec();
        let tag =
            fingerprint_at(0, &test_fingerprint(), &files, &database, SystemTime::now() + Duration::from_secs(60))
                .await;
        assert_eq!(tag, None);
    }

    #[tokio::test]
    async fn config_change_after_the_start_of_a_request_leaves_the_old_tag() {
        let app_state = create_test_app_state(crate::model::Config::default());
        let dir = tempfile::tempdir().expect("temp dir");
        let database = dir.path().join("live.db");
        std::fs::write(&database, "one").expect("write db");
        let times = std::fs::FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(60));
        std::fs::File::options().write(true).open(&database).and_then(|file| file.set_times(times)).expect("mtime");
        let files = database_files(&database).to_vec();
        let ctx = test_fingerprint();
        let begin = || ListRequest::new(&app_state.list_etag, &app_state.app_config, None);

        let running = begin();
        let sources = (*app_state.app_config.sources.load_full()).clone();
        app_state.app_config.sources.store(Arc::new(sources));
        let old = fingerprint(&running, &ctx, &files, &database).await.expect("tag");
        let current = fingerprint(&begin(), &ctx, &files, &database).await.expect("tag");
        assert_ne!(old, current);
    }

    #[tokio::test]
    async fn epoch_rises_only_when_a_watched_snapshot_is_replaced() {
        let app_state = create_test_app_state(crate::model::Config::default());
        let state = &app_state.list_etag;
        assert_eq!(state.epoch(&app_state.app_config), 0);
        assert_eq!(state.epoch(&app_state.app_config), 0);
        let sources = (*app_state.app_config.sources.load_full()).clone();
        app_state.app_config.sources.store(Arc::new(sources));
        assert_eq!(state.epoch(&app_state.app_config), 1);
        assert_eq!(state.epoch(&app_state.app_config), 1);
    }
}
