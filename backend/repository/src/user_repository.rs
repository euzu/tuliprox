use crate::{api_user_recovery::ApiUserRepository, storage_const, xtream_get_playlist_categories, BPlusTree};
use chrono::Local;
use log::error;
use shared::model::{
    ClusterFlags, PlaylistBouquetDto, PlaylistClusterBouquetDto, ProxyType, ProxyUserStatus, TargetBouquetMode,
    TargetType, XtreamCluster,
};
use std::{
    collections::{HashMap, HashSet},
    io::Error,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::task;
use tuliprox_core::{
    model::{AppConfig, Config, NetworkAccess, PlaylistXtreamCategory, ProxyUserCredentials, TargetUser},
    utils,
    utils::json_write_documents_to_file,
};

// V8 (current): added player_features. V1-V7 are migrated to V8 at startup
// by `startup_migration::migrate_user_db_schema`.
// MessagePack encodes fields positionally: empty optional fields must retain
// their slots as nil so runtime writes remain readable as V8 on the next startup.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredProxyUserCredentials {
    pub target: String,
    pub username: String,
    pub password: String,
    pub token: Option<String>,
    pub proxy: ProxyType,
    pub server: Option<String>,
    pub epg_timeshift: Option<String>,
    pub epg_request_timeshift: Option<String>,
    pub created_at: Option<i64>,
    pub exp_date: Option<i64>,
    pub max_connections: Option<u32>,
    pub status: Option<ProxyUserStatus>,
    pub output_clusters: ClusterFlags,
    pub ui_enabled: bool,
    pub comment: Option<String>,
    pub priority: Option<i8>,
    pub soft_connections: Option<u16>,
    pub soft_priority: Option<i8>,
    #[serde(default)]
    pub network_access: Option<shared::model::NetworkAccessDto>,
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(default)]
    pub filter: Option<String>,
    #[serde(default, with = "named_player_features")]
    pub player_features: Option<shared::model::PlayerFeaturesDto>,
}

/// Stores `player_features` as a keyed map instead of a positional `MessagePack` array.
///
/// The DTO skips unset fields when serialized; positionally encoded, a skipped field would
/// shift every later field into the wrong slot. A keyed map keeps the omission harmless and
/// lets new fields be added without a schema bump.
#[allow(clippy::ref_option)]
pub(crate) mod named_player_features {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use shared::model::PlayerFeaturesDto;

    pub fn serialize<S: Serializer>(value: &Option<PlayerFeaturesDto>, serializer: S) -> Result<S::Ok, S::Error> {
        value.as_ref().map(serde_json::to_value).transpose().map_err(serde::ser::Error::custom)?.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<PlayerFeaturesDto>, D::Error> {
        Option::<serde_json::Value>::deserialize(deserializer)?
            .map(serde_json::from_value)
            .transpose()
            .map_err(serde::de::Error::custom)
    }
}

impl StoredProxyUserCredentials {
    fn from(proxy: &ProxyUserCredentials, target_name: &str) -> Self {
        Self {
            target: String::from(target_name),
            username: proxy.username.clone(),
            password: proxy.password.clone(),
            token: proxy.token.clone(),
            proxy: proxy.proxy,
            server: proxy.server.clone(),
            epg_timeshift: proxy.epg_timeshift.clone(),
            epg_request_timeshift: proxy.epg_request_timeshift.clone(),
            created_at: proxy.created_at,
            exp_date: proxy.exp_date,
            // Persist raw (pre-plan-resolution) values; resolution re-runs on load.
            max_connections: if proxy.raw_max_connections > 0 { Some(proxy.raw_max_connections) } else { None },
            status: proxy.status,
            output_clusters: proxy.raw_output_clusters.unwrap_or_else(ClusterFlags::all),
            ui_enabled: proxy.ui_enabled,
            comment: proxy.comment.clone(),
            priority: if proxy.priority != 0 { Some(proxy.priority) } else { None },
            soft_connections: if proxy.raw_soft_connections > 0 { Some(proxy.raw_soft_connections) } else { None },
            soft_priority: if proxy.soft_priority != 0 { Some(proxy.soft_priority) } else { None },
            network_access: proxy.network_access.as_ref().map(Into::into),
            plan: proxy.plan.clone(),
            filter: proxy.filter.clone(),
            player_features: proxy.raw_player_features.clone(),
        }
    }

    fn to(stored: &StoredProxyUserCredentials) -> ProxyUserCredentials {
        let raw_output_clusters = if stored.output_clusters.is_all() { None } else { Some(stored.output_clusters) };
        let raw_max_connections = stored.max_connections.unwrap_or_default();
        let raw_soft_connections = stored.soft_connections.unwrap_or(0);
        ProxyUserCredentials {
            username: stored.username.clone(),
            password: stored.password.clone(),
            token: stored.token.clone(),
            proxy: stored.proxy,
            server: stored.server.clone(),
            epg_timeshift: stored.epg_timeshift.clone(),
            epg_request_timeshift: stored.epg_request_timeshift.clone(),
            created_at: stored.created_at,
            exp_date: stored.exp_date,
            max_connections: raw_max_connections,
            status: stored.status,
            output_clusters: stored.output_clusters,
            ui_enabled: stored.ui_enabled,
            comment: stored.comment.clone(),
            priority: stored.priority.unwrap_or(0),
            soft_connections: raw_soft_connections,
            soft_priority: stored.soft_priority.unwrap_or(0),
            t_is_api_user: false,
            network_access: stored.network_access.as_ref().map(NetworkAccess::from),
            plan: stored.plan.clone(),
            filter: stored.filter.clone(),
            raw_output_clusters,
            raw_max_connections,
            raw_soft_connections,
            raw_proxy: if stored.plan.is_some() && stored.proxy == ProxyType::default() {
                None
            } else {
                Some(stored.proxy)
            },
            t_filter: None,
            t_has_unresolved_plan: false,
            t_has_invalid_filter: false,
            player_features: tuliprox_core::model::PlayerFeatures::default(),
            raw_player_features: stored.player_features.clone(),
        }
    }
}

pub fn get_api_user_db_path(cfg: &AppConfig) -> PathBuf {
    let paths = cfg.paths.load();
    PathBuf::from(&paths.config_path).join(storage_const::API_USER_DB_FILE)
}

/// Where User API recovery generations live.
///
/// Beside the database, in the config directory, and deliberately not under
/// `backup_dir`. Startup migration runs before the config is read, so it
/// cannot know `backup_dir`; pointing the two at different roots would leave
/// a migration's export somewhere the runtime never looks. Keeping history
/// next to the data it describes also means a restored config volume yields a
/// consistent pair rather than a split one.
///
/// `backup_dir` keeps its own role: `backup_api_user_db_file` still copies
/// there, which is an independent safety net rather than a competing one.
fn api_user_recovery_root(cfg: &AppConfig) -> PathBuf { PathBuf::from(&cfg.paths.load().config_path) }

/// Open the User API database with its recovery history.
///
/// Every caller goes through here rather than `BPlusTree::load`, so a
/// database that cannot be read is rebuilt from history instead of being
/// silently replaced by an empty one.
fn open_api_user_repository(cfg: &AppConfig) -> Result<ApiUserRepository, Error> {
    let db_path = get_api_user_db_path(cfg);
    let recovery_root = api_user_recovery_root(cfg);
    ApiUserRepository::open(&db_path, &recovery_root)
        .map(|(repository, _report)| repository)
        .map_err(|error| crate::user_db_repair::with_repair_hint_for_data_errors(&db_path, error))
}

fn add_target_user_to_user_tree(
    target_users: &[TargetUser],
    user_tree: &mut BPlusTree<String, StoredProxyUserCredentials>,
) {
    for target_user in target_users {
        for user in &target_user.credentials {
            let store_user: StoredProxyUserCredentials = StoredProxyUserCredentials::from(user, &target_user.target);
            user_tree.insert(user.username.clone(), store_user);
        }
    }
}

pub async fn merge_api_user(cfg: &AppConfig, target_users: &[TargetUser]) -> Result<u64, Error> {
    let path = get_api_user_db_path(cfg);
    let write_lock = cfg.file_locks.write_lock(&path).await;
    let cfg_for_open = cfg.clone();
    let target_users = target_users.to_vec();
    let result = task::spawn_blocking(move || -> Result<u64, Error> {
        let mut repository = open_api_user_repository(&cfg_for_open)?;
        // Merge onto what is stored rather than replacing it: this path adds
        // configured users to an existing set.
        let mut user_tree: BPlusTree<String, StoredProxyUserCredentials> = BPlusTree::new();
        for (username, stored) in repository.load()? {
            user_tree.insert(username, stored);
        }
        add_target_user_to_user_tree(&target_users, &mut user_tree);
        let users: Vec<(String, StoredProxyUserCredentials)> =
            user_tree.into_iter().map(|(name, user)| (name.clone(), user.clone())).collect();
        let count = users.len() as u64;
        repository.commit(users)?;
        Ok(count)
    })
    .await
    .map_err(|err| Error::other(format!("Failed to store user db: {err}")))?;
    drop(write_lock);
    result
}

/// Copies the user database to `backup_dir`, timestamped.
///
/// This is deliberately kept now that the database has a recovery history.
/// The two cover different failures: recovery rebuilds a corrupt or truncated
/// database, but it lives beside that database in the config directory, so
/// losing the config volume loses both. This copy is the only thing that
/// survives that, and it is the reason the recovery root is not moved to
/// `backup_dir` - startup migration runs before the config is read and cannot
/// know that path, so the history has to stay next to the data.
///
/// # Panics
///
/// Will panic if `backup_dir` is not given
pub async fn backup_api_user_db_file(cfg: &AppConfig, path: &Path) {
    if let Some(backup_dir) = cfg.config.load().backup_dir.as_ref() {
        let backup_path = PathBuf::from(backup_dir).join(format!(
            "{}_{}",
            storage_const::API_USER_DB_FILE,
            Local::now().format("%Y%m%d_%H%M%S")
        ));
        let lock = cfg.file_locks.read_lock(path).await;
        let copy_result = tokio::fs::copy(path, &backup_path).await;
        drop(lock);
        if let Err(err) = copy_result {
            error!("Could not backup file {}:{}", backup_path.to_str().unwrap_or("?"), err);
        }
    }
}

pub async fn store_api_user(cfg: &AppConfig, target_users: &[TargetUser]) -> Result<u64, Error> {
    let path = get_api_user_db_path(cfg);
    backup_api_user_db_file(cfg, &path).await;
    let write_lock = cfg.file_locks.write_lock(&path).await;
    let cfg_for_open = cfg.clone();
    let target_users = target_users.to_vec();
    let result = task::spawn_blocking(move || -> Result<u64, Error> {
        let mut user_tree = BPlusTree::<String, StoredProxyUserCredentials>::new();
        add_target_user_to_user_tree(&target_users, &mut user_tree);
        let users: Vec<(String, StoredProxyUserCredentials)> =
            user_tree.into_iter().map(|(name, user)| (name.clone(), user.clone())).collect();
        let count = users.len() as u64;
        let mut repository = open_api_user_repository(&cfg_for_open)?;
        repository.commit(users)?;
        Ok(count)
    })
    .await
    .map_err(|err| Error::other(format!("Failed to store user db: {err}")))?;
    drop(write_lock);
    result
}

fn collect_target_users(user_tree: &BPlusTree<String, StoredProxyUserCredentials>) -> Vec<TargetUser> {
    let mut target_users: HashMap<String, TargetUser> = HashMap::new();
    for (_uname, stored_user) in user_tree {
        let proxy_user: ProxyUserCredentials = StoredProxyUserCredentials::to(stored_user);
        let target_name = stored_user.target.clone();
        match target_users.entry(target_name) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                entry.get_mut().credentials.push(Arc::new(proxy_user));
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry
                    .insert(TargetUser { target: stored_user.target.clone(), credentials: vec![Arc::new(proxy_user)] });
            }
        }
    }
    target_users.into_values().collect()
}

pub async fn load_api_user(cfg: &AppConfig) -> Result<Vec<TargetUser>, Error> {
    let path = get_api_user_db_path(cfg);
    // A write lock although this only reads: opening the recovery journal can
    // adopt a legacy database, repair `CURRENT` or write a checkpoint, and two
    // concurrent opens must not do that at the same time.
    let lock = cfg.file_locks.write_lock(&path).await;
    let cfg_for_open = cfg.clone();
    let result = task::spawn_blocking(move || -> Result<Vec<(String, StoredProxyUserCredentials)>, Error> {
        let mut repository = open_api_user_repository(&cfg_for_open)?;
        repository.load()
    })
    .await;
    drop(lock);
    let stored = result
        .map_err(|err| Error::other(format!("Failed to load user db: {err}")))?
        .map_err(|err| Error::other(format!("Failed to load user db: {err}")))?;
    let mut user_tree: BPlusTree<String, StoredProxyUserCredentials> = BPlusTree::new();
    for (username, user) in stored {
        user_tree.insert(username, user);
    }
    Ok(collect_target_users(&user_tree))
}

pub fn get_user_storage_path(cfg: &Config, username: &str) -> Option<PathBuf> {
    cfg.user_config_dir.as_ref().and_then(|ucd| utils::get_file_path(ucd, Some(std::path::PathBuf::from(username))))
}

fn ensure_user_storage_path(cfg: &Config, username: &str) -> Option<PathBuf> {
    if let Some(path) = get_user_storage_path(cfg, username) {
        if !path.exists() && std::fs::create_dir_all(&path).is_err() {
            error!("Failed to create user config dir, can't create directory {}", path.display());
        }
        Some(path)
    } else {
        None
    }
}

fn user_get_bouquet_path(
    user_storage_path: &Path,
    target: TargetType,
    cluster: XtreamCluster,
    mode: TargetBouquetMode,
) -> PathBuf {
    let file_name = match (mode, cluster) {
        (TargetBouquetMode::Whitelist, XtreamCluster::Live) => storage_const::USER_LIVE_BOUQUET,
        (TargetBouquetMode::Whitelist, XtreamCluster::Video) => storage_const::USER_VOD_BOUQUET,
        (TargetBouquetMode::Whitelist, XtreamCluster::Series) => storage_const::USER_SERIES_BOUQUET,
        (TargetBouquetMode::Blacklist, XtreamCluster::Live) => storage_const::USER_LIVE_BOUQUET_EXCLUDE,
        (TargetBouquetMode::Blacklist, XtreamCluster::Video) => storage_const::USER_VOD_BOUQUET_EXCLUDE,
        (TargetBouquetMode::Blacklist, XtreamCluster::Series) => storage_const::USER_SERIES_BOUQUET_EXCLUDE,
    };
    user_storage_path.join(format!("{}_{file_name}", target.to_string().to_lowercase()))
}

const USER_BOUQUET_CLUSTERS: [XtreamCluster; 3] = [XtreamCluster::Live, XtreamCluster::Video, XtreamCluster::Series];

const fn cluster_bouquet(bouquet: &PlaylistClusterBouquetDto, cluster: XtreamCluster) -> Option<&Vec<String>> {
    match cluster {
        XtreamCluster::Live => bouquet.live.as_ref(),
        XtreamCluster::Video => bouquet.vod.as_ref(),
        XtreamCluster::Series => bouquet.series.as_ref(),
    }
}

async fn remove_file_if_exists(path: &Path) -> Result<(), Error> {
    match tokio::fs::remove_file(path).await {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// Writes the whitelist file of one cluster. Xtream keeps the category objects of the
/// published target, M3U the plain group names. An empty selection removes the file
/// and leaves the cluster unrestricted.
async fn save_user_whitelist_cluster(
    app_config: &AppConfig,
    target_name: &str,
    bouquet_path: &Path,
    target: TargetType,
    cluster: XtreamCluster,
    selection: Option<&Vec<String>>,
) -> Result<(), Error> {
    let Some(selection) = selection else {
        return remove_file_if_exists(bouquet_path).await;
    };
    if target == TargetType::Xtream {
        let Some(xtream_categories) = xtream_get_playlist_categories(app_config, target_name, cluster).await else {
            return Ok(());
        };
        let filtered: Vec<PlaylistXtreamCategory> =
            xtream_categories.iter().filter(|p| selection.contains(&p.name)).cloned().collect();
        if filtered.is_empty() {
            return remove_file_if_exists(bouquet_path).await;
        }
        json_write_documents_to_file(bouquet_path, &filtered)
            .await
            .map_err(|err| Error::other(format!("Failed to write xtream bouquet file: {err}")))
    } else if selection.is_empty() {
        remove_file_if_exists(bouquet_path).await
    } else {
        json_write_documents_to_file(bouquet_path, selection)
            .await
            .map_err(|err| Error::other(format!("Failed to write m3u bouquet file: {err}")))
    }
}

/// Persists one target type. The files of the chosen mode are written before the files of
/// the other mode are removed: an interrupted save leaves the restrictive whitelist in place.
/// Blacklist mode writes a file for every cluster, also an empty one, so that the mode is
/// retained when nothing is excluded.
async fn save_user_bouquet_for_target(
    app_config: &AppConfig,
    target_name: &str,
    storage_path: &Path,
    target: TargetType,
    mode: TargetBouquetMode,
    bouquet: Option<&PlaylistClusterBouquetDto>,
) -> Result<(), Error> {
    let other_mode = match mode {
        TargetBouquetMode::Whitelist => TargetBouquetMode::Blacklist,
        TargetBouquetMode::Blacklist => TargetBouquetMode::Whitelist,
    };
    for cluster in USER_BOUQUET_CLUSTERS {
        let selection = bouquet.and_then(|b| cluster_bouquet(b, cluster));
        let bouquet_path = user_get_bouquet_path(storage_path, target, cluster, mode);
        match mode {
            TargetBouquetMode::Whitelist => {
                save_user_whitelist_cluster(app_config, target_name, &bouquet_path, target, cluster, selection).await?;
            }
            TargetBouquetMode::Blacklist => {
                let mut names = selection.cloned().unwrap_or_default();
                names.sort_unstable();
                names.dedup();
                json_write_documents_to_file(&bouquet_path, &names)
                    .await
                    .map_err(|err| Error::other(format!("Failed to write {target} bouquet exclude file: {err}")))?;
            }
        }
    }
    for cluster in USER_BOUQUET_CLUSTERS {
        remove_file_if_exists(&user_get_bouquet_path(storage_path, target, cluster, other_mode)).await?;
    }
    Ok(())
}

pub async fn save_user_bouquet(
    app_config: &AppConfig,
    target_name: &str,
    username: &str,
    bouquet: &PlaylistBouquetDto,
) -> Result<(), Error> {
    let storage_path = {
        let config = app_config.config.load();
        ensure_user_storage_path(&config, username)
    };
    if let Some(storage_path) = storage_path {
        save_user_bouquet_for_target(
            app_config,
            target_name,
            &storage_path,
            TargetType::Xtream,
            bouquet.xtream_mode,
            bouquet.xtream.as_ref(),
        )
        .await?;
        save_user_bouquet_for_target(
            app_config,
            target_name,
            &storage_path,
            TargetType::M3u,
            bouquet.m3u_mode,
            bouquet.m3u.as_ref(),
        )
        .await?;
        Ok(())
    } else {
        Err(Error::new(std::io::ErrorKind::NotFound, format!("User config path not found for user {username}")))
    }
}

async fn load_user_bouquet_from_file(file: &Path) -> Option<String> {
    tokio::fs::read_to_string(file).await.ok().filter(|content| !(content.is_empty() || content == "null"))
}

/// Parses the stored group names of one cluster. Xtream whitelist files hold category
/// objects; every other file holds plain names.
fn parse_user_bouquet_names(
    content: &str,
    target: TargetType,
    mode: TargetBouquetMode,
) -> serde_json::Result<Vec<String>> {
    if target == TargetType::Xtream && mode == TargetBouquetMode::Whitelist {
        serde_json::from_str::<Vec<PlaylistXtreamCategory>>(content)
            .map(|categories| categories.into_iter().map(|c| c.name).collect())
    } else {
        serde_json::from_str::<Vec<String>>(content)
    }
}

async fn target_has_whitelist_file(storage_path: &Path, target: TargetType) -> bool {
    for cluster in USER_BOUQUET_CLUSTERS {
        let path = user_get_bouquet_path(storage_path, target, cluster, TargetBouquetMode::Whitelist);
        if tokio::fs::try_exists(&path).await.unwrap_or(true) {
            return true;
        }
    }
    false
}

/// Reads the stored bouquet of one cluster. Whitelist files take precedence: an exclude file
/// counts only when no cluster of the target has a whitelist file, so that a save interrupted
/// between the two writes leaves the target a whitelist for every reader.
async fn read_user_cluster_bouquet(
    storage_path: &Path,
    target: TargetType,
    cluster: XtreamCluster,
) -> Option<(TargetBouquetMode, String)> {
    let whitelist = user_get_bouquet_path(storage_path, target, cluster, TargetBouquetMode::Whitelist);
    if let Some(content) = load_user_bouquet_from_file(&whitelist).await {
        return Some((TargetBouquetMode::Whitelist, content));
    }
    let exclude = user_get_bouquet_path(storage_path, target, cluster, TargetBouquetMode::Blacklist);
    let content = load_user_bouquet_from_file(&exclude).await?;
    if target_has_whitelist_file(storage_path, target).await {
        return None;
    }
    Some((TargetBouquetMode::Blacklist, content))
}

/// Returns the stored mode and groups of `target` for the bouquet editor, or `None` when the
/// user has no storage directory.
pub async fn load_user_bouquet(
    cfg: &Config,
    username: &str,
    target: TargetType,
) -> Option<(TargetBouquetMode, PlaylistClusterBouquetDto)> {
    let storage_path = get_user_storage_path(cfg, username).filter(|path| path.exists())?;
    let mut mode = TargetBouquetMode::Whitelist;
    let mut groups = PlaylistClusterBouquetDto::default();
    for cluster in USER_BOUQUET_CLUSTERS {
        let Some((cluster_mode, content)) = read_user_cluster_bouquet(&storage_path, target, cluster).await else {
            continue;
        };
        if cluster_mode == TargetBouquetMode::Blacklist {
            mode = TargetBouquetMode::Blacklist;
        }
        let names = match parse_user_bouquet_names(&content, target, cluster_mode) {
            Ok(names) => names,
            Err(err) => {
                error!("Failed to parse {target} bouquet file for user '{username}' ({cluster}): {err}");
                continue;
            }
        };
        match cluster {
            XtreamCluster::Live => groups.live = Some(names),
            XtreamCluster::Video => groups.vod = Some(names),
            XtreamCluster::Series => groups.series = Some(names),
        }
    }
    Some((mode, groups))
}

/// Group filter from a user bouquet: a whitelist lets only the listed names pass, a
/// blacklist lets every other name pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserBouquetFilter {
    mode: TargetBouquetMode,
    names: HashSet<Arc<str>>,
}

impl UserBouquetFilter {
    #[inline]
    pub fn allows(&self, group: &str) -> bool {
        self.names.contains(group) == (self.mode == TargetBouquetMode::Whitelist)
    }
}

/// Returns the group filter of `username` for `cluster`, or `None` when no bouquet restricts
/// the user. An unreadable bouquet file lets no group pass.
pub async fn user_get_bouquet_filter(
    config: &Config,
    username: &str,
    target: TargetType,
    cluster: XtreamCluster,
) -> Option<UserBouquetFilter> {
    let storage_path = get_user_storage_path(config, username)?;
    let (mode, content) = read_user_cluster_bouquet(&storage_path, target, cluster).await?;
    match parse_user_bouquet_names(&content, target, mode) {
        Ok(names) if mode == TargetBouquetMode::Blacklist && names.is_empty() => None,
        Ok(names) => Some(UserBouquetFilter { mode, names: names.into_iter().map(Arc::from).collect() }),
        Err(err) => {
            error!("Failed to parse {target} bouquet file for user '{username}' ({cluster}): {err}");
            Some(UserBouquetFilter { mode: TargetBouquetMode::Whitelist, names: HashSet::new() })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_config::{app_config_from, empty_paths};
    use shared::model::{ClusterFlags, ConfigPaths, ProxyType, ProxyUserStatus};
    use std::sync::Arc;
    use tempfile::tempdir;
    use tuliprox_core::{model::Config, utils::file_exists_async};

    fn make_test_credential(username: &str, status: ProxyUserStatus) -> ProxyUserCredentials {
        ProxyUserCredentials {
            username: username.to_string(),
            password: "Test".to_string(),
            token: Some("Test".to_string()),
            proxy: ProxyType::Reverse(None),
            server: Some("default".to_string()),
            epg_timeshift: None,
            epg_request_timeshift: None,
            created_at: None,
            exp_date: Some(1_672_705_545),
            max_connections: 1,
            status: Some(status),
            output_clusters: ClusterFlags::all(),
            ui_enabled: true,
            comment: None,
            priority: 0,
            soft_connections: 0,
            soft_priority: 0,
            t_is_api_user: false,
            network_access: None,
            plan: None,
            filter: None,
            raw_output_clusters: None,
            raw_max_connections: 1,
            raw_soft_connections: 0,
            raw_proxy: Some(ProxyType::Reverse(None)),
            t_filter: None,
            t_has_unresolved_plan: false,
            t_has_invalid_filter: false,
            player_features: tuliprox_core::model::PlayerFeatures::default(),
            raw_player_features: None,
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    pub async fn save_target_user() {
        let user = TargetUser {
            target: "test".to_string(),
            credentials: vec![
                Arc::new(make_test_credential("Test", ProxyUserStatus::Active)),
                Arc::new(make_test_credential("Test2", ProxyUserStatus::Expired)),
                Arc::new(make_test_credential("Test3", ProxyUserStatus::Expired)),
                Arc::new({
                    let mut c = make_test_credential("Test4", ProxyUserStatus::Expired);
                    c.output_clusters = ClusterFlags::Live | ClusterFlags::Vod;
                    // keep raw values in sync: the serializer persists the raw fields
                    c.raw_output_clusters = Some(ClusterFlags::Live | ClusterFlags::Vod);
                    c.priority = -10;
                    c.soft_connections = 2;
                    c.raw_soft_connections = 2;
                    c.soft_priority = -3;
                    c.network_access = Some(tuliprox_core::model::NetworkAccess {
                        allowed_countries: vec!["DE".to_string(), "AT".to_string()],
                        allowed_networks: vec!["10.0.0.0/8".parse().unwrap(), "192.168.1.0/24".parse().unwrap()],
                    });
                    c
                }),
            ],
        };

        let config_dir = tempdir().expect("tempdir should succeed");
        let storage_dir = tempdir().expect("tempdir should succeed");
        let cfg = app_config_from(
            Config::default(),
            ConfigPaths {
                config_path: config_dir.path().to_string_lossy().to_string(),
                storage_path: storage_dir.path().to_string_lossy().to_string(),
                ..empty_paths()
            },
            None,
        );
        let target_user = vec![user];
        store_api_user(&cfg, &target_user).await.expect("the users must be stored");

        let user_list = load_api_user(&cfg).await;
        assert!(user_list.is_ok(), "loading must succeed: {:?}", user_list.as_ref().err());
        assert_eq!(user_list.as_ref().unwrap().len(), 1);
        let loaded = user_list.as_ref().unwrap().first().unwrap();
        assert_eq!(loaded.credentials.len(), 4);
        // Verify non-zero priority survives the store/load round-trip.
        let test4 = loaded.credentials.iter().find(|c| c.username == "Test4").unwrap();
        assert_eq!(test4.priority, -10);
        assert_eq!(test4.soft_connections, 2);
        assert_eq!(test4.soft_priority, -3);
        assert_eq!(test4.output_clusters, ClusterFlags::Live | ClusterFlags::Vod);
        // Verify network_access round-trip (allowed_countries + allowed_networks).
        let test4_na = test4.network_access.as_ref().expect("Test4 network_access should be set");
        let mut countries = test4_na.allowed_countries.clone();
        countries.sort();
        assert_eq!(countries, vec!["AT", "DE"]);
        let networks: Vec<String> = test4_na.allowed_networks.iter().map(std::string::ToString::to_string).collect();
        assert_eq!(networks.len(), 2);
        assert!(networks.iter().any(|n| n == "10.0.0.0/8"));
        assert!(networks.iter().any(|n| n == "192.168.1.0/24"));
    }

    #[tokio::test]
    async fn store_and_load_api_user_preserves_raw_player_features() {
        let dir = tempdir().expect("tempdir should succeed");
        let cfg = app_config_from(
            Config::default(),
            ConfigPaths {
                config_path: dir.path().to_string_lossy().to_string(),
                storage_path: dir.path().to_string_lossy().to_string(),
                ..empty_paths()
            },
            None,
        );

        let mut cred = ProxyUserCredentials::default();
        cred.username = "alice".to_string();
        cred.password = "secret".to_string();
        cred.raw_player_features = Some(shared::model::PlayerFeaturesDto {
            source_switch: Some(true),
            joinable_streams: Some(true),
            recording: Some(shared::model::PlayerRecordingLevel::Private),
            recording_quota: Some(shared::model::ByteSize::new("20GB")),
            max_concurrent_recordings: Some(2),
            free_shared_joins: Some(true),
            max_free_shared_joins: Some(3),
            ..Default::default()
        });

        let user = TargetUser { target: "main".to_string(), credentials: vec![Arc::new(cred)] };

        store_api_user(&cfg, &[user]).await.expect("user must be stored");

        let loaded = load_api_user(&cfg).await.expect("loading must succeed");
        let creds = loaded[0].credentials.first().expect("credential must exist");
        assert_eq!(
            creds.raw_player_features,
            Some(shared::model::PlayerFeaturesDto {
                source_switch: Some(true),
                joinable_streams: Some(true),
                recording: Some(shared::model::PlayerRecordingLevel::Private),
                recording_quota: Some(shared::model::ByteSize::new("20GB")),
                max_concurrent_recordings: Some(2),
                free_shared_joins: Some(true),
                max_free_shared_joins: Some(3),
                ..Default::default()
            })
        );
        assert_eq!(
            creds
                .raw_player_features
                .as_ref()
                .and_then(|f| f.recording_quota.as_ref())
                .map(shared::model::ByteSize::as_str),
            Some("20GB")
        );
    }

    #[tokio::test]
    async fn store_and_load_api_user_preserves_api_enabled_false() {
        let dir = tempdir().expect("tempdir should succeed");
        let cfg = app_config_from(
            Config::default(),
            ConfigPaths {
                config_path: dir.path().to_string_lossy().to_string(),
                storage_path: dir.path().to_string_lossy().to_string(),
                ..empty_paths()
            },
            None,
        );

        let mut cred = ProxyUserCredentials::default();
        cred.username = "player_test".to_string();
        cred.password = "secret".to_string();
        cred.raw_player_features =
            Some(shared::model::PlayerFeaturesDto { api_enabled: Some(false), ..Default::default() });

        let user = TargetUser { target: "main".to_string(), credentials: vec![Arc::new(cred)] };

        store_api_user(&cfg, &[user]).await.expect("user must be stored");

        let loaded = load_api_user(&cfg).await.expect("loading must succeed");
        let creds = loaded[0].credentials.first().expect("credential must exist");
        assert_eq!(
            creds.raw_player_features,
            Some(shared::model::PlayerFeaturesDto { api_enabled: Some(false), ..Default::default() })
        );
    }

    #[tokio::test]
    async fn store_and_load_api_user_preserves_private_recordings_false() {
        let dir = tempdir().expect("tempdir should succeed");
        let cfg = app_config_from(
            Config::default(),
            ConfigPaths {
                config_path: dir.path().to_string_lossy().to_string(),
                storage_path: dir.path().to_string_lossy().to_string(),
                ..empty_paths()
            },
            None,
        );

        let mut cred = ProxyUserCredentials::default();
        cred.username = "private_off".to_string();
        cred.password = "secret".to_string();
        cred.raw_player_features =
            Some(shared::model::PlayerFeaturesDto { private_recordings: Some(false), ..Default::default() });

        let user = TargetUser { target: "main".to_string(), credentials: vec![Arc::new(cred)] };

        store_api_user(&cfg, &[user]).await.expect("user must be stored");

        let loaded = load_api_user(&cfg).await.expect("loading must succeed");
        let creds = loaded[0].credentials.first().expect("credential must exist");
        assert_eq!(
            creds.raw_player_features.as_ref().and_then(|f| f.private_recordings),
            Some(false),
            "the stored flag must survive the keyed player feature map"
        );
    }

    /// Startup migration runs before the config is read, so it can only ever
    /// use the config directory. If the runtime looked anywhere else, a
    /// migration's export would land where nothing reads it.
    #[test]
    fn the_recovery_history_lives_beside_the_database() {
        let dir = tempdir().expect("tempdir should succeed");
        let cfg = app_config_from(
            Config::default(),
            ConfigPaths {
                config_path: dir.path().to_string_lossy().to_string(),
                storage_path: dir.path().to_string_lossy().to_string(),
                ..empty_paths()
            },
            None,
        );

        let db_path = get_api_user_db_path(&cfg);
        let recovery_root = api_user_recovery_root(&cfg);
        assert_eq!(
            Some(recovery_root.as_path()),
            db_path.parent(),
            "recovery history must sit beside the database it describes"
        );
    }

    fn user_bouquet_test_config(dir: &Path) -> Config {
        Config { user_config_dir: Some(dir.to_string_lossy().into_owned()), ..Config::default() }
    }

    fn names(values: &[&str]) -> HashSet<Arc<str>> { values.iter().map(|value| Arc::from(*value)).collect() }

    #[tokio::test]
    async fn save_xtream_user_bouquet_removes_existing_file_when_selection_is_none() {
        let dir = tempdir().expect("tempdir should succeed");
        let bouquet_path =
            user_get_bouquet_path(dir.path(), TargetType::Xtream, XtreamCluster::Live, TargetBouquetMode::Whitelist);
        tokio::fs::write(&bouquet_path, "[]").await.expect("test bouquet file should be created");

        let app_config = app_config_from(Config::default(), empty_paths(), None);

        save_user_bouquet_for_target(
            &app_config,
            "target",
            dir.path(),
            TargetType::Xtream,
            TargetBouquetMode::Whitelist,
            None,
        )
        .await
        .expect("saving empty xtream bouquet should succeed");

        assert!(
            !file_exists_async(&bouquet_path).await,
            "xtream bouquet file should be removed when no explicit selection is stored"
        );
    }

    #[tokio::test]
    async fn xtream_whitelist_filter_handles_missing_valid_and_corrupt_files() {
        let dir = tempdir().expect("tempdir should succeed");
        let config = user_bouquet_test_config(dir.path());

        // Missing file -> unrestricted (None).
        assert_eq!(user_get_bouquet_filter(&config, "alice", TargetType::Xtream, XtreamCluster::Live).await, None);

        // Stored categories -> extracts category names regardless of stored ids.
        let user_dir = dir.path().join("alice");
        tokio::fs::create_dir_all(&user_dir).await.expect("create user dir");
        let bouquet_path =
            user_get_bouquet_path(&user_dir, TargetType::Xtream, XtreamCluster::Live, TargetBouquetMode::Whitelist);
        let stored = vec![
            PlaylistXtreamCategory { id: 10, name: "Sports".to_string() },
            PlaylistXtreamCategory { id: 20, name: "News".to_string() },
        ];
        json_write_documents_to_file(&bouquet_path, &stored).await.expect("write bouquet");
        assert_eq!(
            user_get_bouquet_filter(&config, "alice", TargetType::Xtream, XtreamCluster::Live).await,
            Some(UserBouquetFilter { mode: TargetBouquetMode::Whitelist, names: names(&["Sports", "News"]) })
        );

        // Corrupt JSON -> fail-closed empty whitelist rather than unrestricted None.
        tokio::fs::write(&bouquet_path, "{not-json").await.expect("write corrupt bouquet");
        assert_eq!(
            user_get_bouquet_filter(&config, "alice", TargetType::Xtream, XtreamCluster::Live).await,
            Some(UserBouquetFilter { mode: TargetBouquetMode::Whitelist, names: HashSet::new() })
        );
    }

    #[tokio::test]
    async fn m3u_whitelist_filter_handles_missing_valid_and_corrupt_files() {
        let dir = tempdir().expect("tempdir should succeed");
        let config = user_bouquet_test_config(dir.path());

        assert_eq!(user_get_bouquet_filter(&config, "alice", TargetType::M3u, XtreamCluster::Live).await, None);

        let user_dir = dir.path().join("alice");
        tokio::fs::create_dir_all(&user_dir).await.expect("create user dir");
        let bouquet_path =
            user_get_bouquet_path(&user_dir, TargetType::M3u, XtreamCluster::Live, TargetBouquetMode::Whitelist);
        let stored = vec!["Sports".to_string(), "News".to_string()];
        json_write_documents_to_file(&bouquet_path, &stored).await.expect("write bouquet");
        assert_eq!(
            user_get_bouquet_filter(&config, "alice", TargetType::M3u, XtreamCluster::Live).await,
            Some(UserBouquetFilter { mode: TargetBouquetMode::Whitelist, names: names(&["Sports", "News"]) })
        );

        tokio::fs::write(&bouquet_path, "{not-json").await.expect("write corrupt bouquet");
        assert_eq!(
            user_get_bouquet_filter(&config, "alice", TargetType::M3u, XtreamCluster::Live).await,
            Some(UserBouquetFilter { mode: TargetBouquetMode::Whitelist, names: HashSet::new() })
        );
    }

    #[test]
    fn bouquet_filter_allows_matches_the_mode() {
        let whitelist = UserBouquetFilter { mode: TargetBouquetMode::Whitelist, names: names(&["News"]) };
        let blacklist = UserBouquetFilter { mode: TargetBouquetMode::Blacklist, names: names(&["News"]) };
        assert!(whitelist.allows("News"));
        assert!(!whitelist.allows("Sports"));
        assert!(!blacklist.allows("News"));
        assert!(blacklist.allows("Sports"));
    }

    #[tokio::test]
    async fn blacklist_save_replaces_whitelist_and_keeps_the_mode_without_exclusions() {
        let dir = tempdir().expect("tempdir should succeed");
        let config = user_bouquet_test_config(dir.path());
        let app_config = app_config_from(config.clone(), empty_paths(), None);
        let user_dir = dir.path().join("alice");
        tokio::fs::create_dir_all(&user_dir).await.expect("create user dir");
        let m3u_whitelist =
            user_get_bouquet_path(&user_dir, TargetType::M3u, XtreamCluster::Live, TargetBouquetMode::Whitelist);
        json_write_documents_to_file(&m3u_whitelist, &vec!["News".to_string()]).await.expect("write whitelist");

        let bouquet = PlaylistBouquetDto {
            m3u: Some(PlaylistClusterBouquetDto {
                live: Some(vec!["Sports".to_string(), "Adult".to_string(), "Sports".to_string()]),
                ..Default::default()
            }),
            m3u_mode: TargetBouquetMode::Blacklist,
            ..Default::default()
        };
        save_user_bouquet(&app_config, "target", "alice", &bouquet).await.expect("save blacklist");

        assert!(!file_exists_async(&m3u_whitelist).await, "the whitelist file of the other mode is removed");
        let filter = user_get_bouquet_filter(&config, "alice", TargetType::M3u, XtreamCluster::Live)
            .await
            .expect("blacklist filter");
        assert_eq!(
            filter,
            UserBouquetFilter { mode: TargetBouquetMode::Blacklist, names: names(&["Adult", "Sports"]) }
        );
        assert!(filter.allows("A group added later"));
        assert_eq!(user_get_bouquet_filter(&config, "alice", TargetType::M3u, XtreamCluster::Video).await, None);
        assert_eq!(
            load_user_bouquet(&config, "alice", TargetType::M3u).await,
            Some((
                TargetBouquetMode::Blacklist,
                PlaylistClusterBouquetDto {
                    live: Some(vec!["Adult".to_string(), "Sports".to_string()]),
                    vod: Some(Vec::new()),
                    series: Some(Vec::new()),
                }
            ))
        );

        let empty_blacklist = PlaylistBouquetDto { m3u_mode: TargetBouquetMode::Blacklist, ..Default::default() };
        save_user_bouquet(&app_config, "target", "alice", &empty_blacklist).await.expect("save empty blacklist");
        assert_eq!(user_get_bouquet_filter(&config, "alice", TargetType::M3u, XtreamCluster::Live).await, None);
        assert_eq!(
            load_user_bouquet(&config, "alice", TargetType::M3u).await.map(|(mode, _)| mode),
            Some(TargetBouquetMode::Blacklist)
        );

        save_user_bouquet(&app_config, "target", "alice", &PlaylistBouquetDto::default())
            .await
            .expect("save whitelist");
        for cluster in USER_BOUQUET_CLUSTERS {
            assert!(
                !file_exists_async(&user_get_bouquet_path(
                    &user_dir,
                    TargetType::M3u,
                    cluster,
                    TargetBouquetMode::Blacklist
                ))
                .await
            );
        }
        assert_eq!(
            load_user_bouquet(&config, "alice", TargetType::M3u).await,
            Some((TargetBouquetMode::Whitelist, PlaylistClusterBouquetDto::default()))
        );
    }

    #[tokio::test]
    async fn whitelist_file_takes_precedence_over_an_exclude_file() {
        let dir = tempdir().expect("tempdir should succeed");
        let config = user_bouquet_test_config(dir.path());
        let user_dir = dir.path().join("alice");
        tokio::fs::create_dir_all(&user_dir).await.expect("create user dir");
        let whitelist =
            user_get_bouquet_path(&user_dir, TargetType::M3u, XtreamCluster::Live, TargetBouquetMode::Whitelist);
        let blacklist =
            user_get_bouquet_path(&user_dir, TargetType::M3u, XtreamCluster::Live, TargetBouquetMode::Blacklist);
        json_write_documents_to_file(&whitelist, &vec!["News".to_string()]).await.expect("write whitelist");
        json_write_documents_to_file(&blacklist, &vec!["Sports".to_string()]).await.expect("write blacklist");

        assert_eq!(
            user_get_bouquet_filter(&config, "alice", TargetType::M3u, XtreamCluster::Live).await,
            Some(UserBouquetFilter { mode: TargetBouquetMode::Whitelist, names: names(&["News"]) })
        );

        // A whitelist file of another cluster also keeps the exclude file of this cluster inactive.
        let vod_blacklist =
            user_get_bouquet_path(&user_dir, TargetType::M3u, XtreamCluster::Video, TargetBouquetMode::Blacklist);
        json_write_documents_to_file(&vod_blacklist, &vec!["Horror".to_string()]).await.expect("write vod blacklist");
        assert_eq!(user_get_bouquet_filter(&config, "alice", TargetType::M3u, XtreamCluster::Video).await, None);
        assert_eq!(
            load_user_bouquet(&config, "alice", TargetType::M3u).await,
            Some((
                TargetBouquetMode::Whitelist,
                PlaylistClusterBouquetDto { live: Some(vec!["News".to_string()]), vod: None, series: None }
            ))
        );
    }

    #[tokio::test]
    async fn empty_m3u_whitelist_selection_leaves_the_cluster_unrestricted() {
        let dir = tempdir().expect("tempdir should succeed");
        let config = user_bouquet_test_config(dir.path());
        let app_config = app_config_from(config.clone(), empty_paths(), None);
        let bouquet = PlaylistBouquetDto {
            m3u: Some(PlaylistClusterBouquetDto { live: Some(Vec::new()), ..Default::default() }),
            ..Default::default()
        };
        save_user_bouquet(&app_config, "target", "alice", &bouquet).await.expect("save whitelist");
        assert_eq!(user_get_bouquet_filter(&config, "alice", TargetType::M3u, XtreamCluster::Live).await, None);
    }
}
