use crate::{api_user_recovery::ApiUserRepository, storage_const, xtream_get_playlist_categories, BPlusTree};
use chrono::Local;
use log::error;
use shared::model::{
    ClusterFlags, PlaylistBouquetDto, PlaylistClusterBouquetDto, ProxyType, ProxyUserStatus, TargetType, XtreamCluster,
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
    utils::{file_exists_async, json_write_documents_to_file},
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

fn user_get_live_bouquet_path(user_storage_path: &Path, target: TargetType) -> PathBuf {
    user_storage_path.join(PathBuf::from(format!(
        "{}_{}",
        target.to_string().to_lowercase(),
        storage_const::USER_LIVE_BOUQUET
    )))
}

fn user_get_vod_bouquet_path(user_storage_path: &Path, target: TargetType) -> PathBuf {
    user_storage_path.join(PathBuf::from(format!(
        "{}_{}",
        target.to_string().to_lowercase(),
        storage_const::USER_VOD_BOUQUET
    )))
}

fn user_get_series_bouquet_path(user_storage_path: &Path, target: TargetType) -> PathBuf {
    user_storage_path.join(PathBuf::from(format!(
        "{}_{}",
        target.to_string().to_lowercase(),
        storage_const::USER_SERIES_BOUQUET
    )))
}

async fn save_xtream_user_bouquet_for_target(
    app_config: &AppConfig,
    target_name: &str,
    storage_path: &Path,
    cluster: XtreamCluster,
    bouquet: Option<&Vec<String>>,
) -> Result<(), Error> {
    let bouquet_path = match cluster {
        XtreamCluster::Live => user_get_live_bouquet_path(storage_path, TargetType::Xtream),
        XtreamCluster::Video => user_get_vod_bouquet_path(storage_path, TargetType::Xtream),
        XtreamCluster::Series => user_get_series_bouquet_path(storage_path, TargetType::Xtream),
    };

    match bouquet {
        Some(bouquet_categories) => {
            if let Some(xtream_categories) = xtream_get_playlist_categories(app_config, target_name, cluster).await {
                let filtered: Vec<PlaylistXtreamCategory> =
                    xtream_categories.iter().filter(|p| bouquet_categories.contains(&p.name)).cloned().collect();
                if filtered.is_empty() {
                    if file_exists_async(&bouquet_path).await {
                        tokio::fs::remove_file(bouquet_path).await?;
                    }
                } else {
                    json_write_documents_to_file(&bouquet_path, &filtered)
                        .await
                        .map_err(|err| Error::other(format!("Failed to write xtream bouquet file: {err}")))?;
                }
            }
        }
        None => {
            if file_exists_async(&bouquet_path).await {
                tokio::fs::remove_file(bouquet_path).await?;
            }
        }
    }

    Ok(())
}

async fn save_m3u_user_bouquet_for_target(
    storage_path: &Path,
    target: TargetType,
    cluster: XtreamCluster,
    bouquet: Option<&Vec<String>>,
) -> Result<(), Error> {
    let bouquet_path = match cluster {
        XtreamCluster::Live => user_get_live_bouquet_path(storage_path, target),
        XtreamCluster::Video => user_get_vod_bouquet_path(storage_path, target),
        XtreamCluster::Series => user_get_series_bouquet_path(storage_path, target),
    };
    match bouquet {
        Some(bouquet_categories) => {
            let categories = bouquet_categories.clone();
            json_write_documents_to_file(&bouquet_path, &categories)
                .await
                .map_err(|err| Error::other(format!("Failed to write m3u bouquet file: {err}")))?;
        }
        None => {
            if bouquet_path.exists() {
                tokio::fs::remove_file(bouquet_path).await?;
            }
        }
    }

    Ok(())
}

async fn save_user_bouquet_for_target(
    app_config: &AppConfig,
    target_name: &str,
    storage_path: &Path,
    target: TargetType,
    bouquet: Option<&PlaylistClusterBouquetDto>,
) -> Result<(), Error> {
    if target == TargetType::Xtream {
        save_xtream_user_bouquet_for_target(
            app_config,
            target_name,
            storage_path,
            XtreamCluster::Live,
            bouquet.and_then(|b| b.live.as_ref()),
        )
        .await?;
        save_xtream_user_bouquet_for_target(
            app_config,
            target_name,
            storage_path,
            XtreamCluster::Video,
            bouquet.and_then(|b| b.vod.as_ref()),
        )
        .await?;
        save_xtream_user_bouquet_for_target(
            app_config,
            target_name,
            storage_path,
            XtreamCluster::Series,
            bouquet.and_then(|b| b.series.as_ref()),
        )
        .await?;
    } else {
        save_m3u_user_bouquet_for_target(
            storage_path,
            target,
            XtreamCluster::Live,
            bouquet.and_then(|b| b.live.as_ref()),
        )
        .await?;
        save_m3u_user_bouquet_for_target(
            storage_path,
            target,
            XtreamCluster::Video,
            bouquet.and_then(|b| b.vod.as_ref()),
        )
        .await?;
        save_m3u_user_bouquet_for_target(
            storage_path,
            target,
            XtreamCluster::Series,
            bouquet.and_then(|b| b.series.as_ref()),
        )
        .await?;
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
            bouquet.xtream.as_ref(),
        )
        .await?;
        save_user_bouquet_for_target(app_config, target_name, &storage_path, TargetType::M3u, bouquet.m3u.as_ref())
            .await?;
        Ok(())
    } else {
        Err(Error::new(std::io::ErrorKind::NotFound, format!("User config path not found for user {username}")))
    }
}

async fn load_user_bouquet_from_file(file: &Path) -> Option<String> {
    tokio::fs::read_to_string(file).await.ok().filter(|content| !(content.is_empty() || content == "null"))
}

fn convert_xtream_user_bouquet(bouquet_cluster: Option<String>) -> Option<String> {
    bouquet_cluster
        .and_then(|c| serde_json::from_str::<Vec<PlaylistXtreamCategory>>(&c).ok())
        .map(|v| v.into_iter().map(|c| c.name).collect::<Vec<_>>())
        .and_then(|v| serde_json::to_string(&v).ok())
}

pub async fn load_user_bouquet_as_json(cfg: &Config, username: &str, target: TargetType) -> Option<String> {
    if let Some(storage_path) = get_user_storage_path(cfg, username) {
        if storage_path.exists() {
            let live_content = load_user_bouquet_from_file(&user_get_live_bouquet_path(&storage_path, target)).await;
            let vod_content = load_user_bouquet_from_file(&user_get_vod_bouquet_path(&storage_path, target)).await;
            let series_content =
                load_user_bouquet_from_file(&user_get_series_bouquet_path(&storage_path, target)).await;
            let (live, vod, series) = if target == TargetType::Xtream {
                (
                    convert_xtream_user_bouquet(live_content),
                    convert_xtream_user_bouquet(vod_content),
                    convert_xtream_user_bouquet(series_content),
                )
            } else {
                (live_content, vod_content, series_content)
            };
            return Some(format!(
                r#"{{"live": {}, "vod": {}, "series": {} }}"#,
                live.unwrap_or("null".to_string()),
                vod.unwrap_or("null".to_string()),
                series.unwrap_or("null".to_string()),
            ));
        }
    }
    None
}

async fn user_get_cluster_bouquet(
    cfg: &Config,
    username: &str,
    target: TargetType,
    cluster: XtreamCluster,
) -> Option<String> {
    if let Some(storage_path) = get_user_storage_path(cfg, username) {
        if storage_path.exists() {
            return load_user_bouquet_from_file(&match cluster {
                XtreamCluster::Live => user_get_live_bouquet_path(&storage_path, target),
                XtreamCluster::Video => user_get_vod_bouquet_path(&storage_path, target),
                XtreamCluster::Series => user_get_series_bouquet_path(&storage_path, target),
            })
            .await;
        }
    }
    None
}

pub async fn user_get_live_bouquet(cfg: &Config, username: &str, target: TargetType) -> Option<String> {
    user_get_cluster_bouquet(cfg, username, target, XtreamCluster::Live).await
}

pub async fn user_get_vod_bouquet(cfg: &Config, username: &str, target: TargetType) -> Option<String> {
    user_get_cluster_bouquet(cfg, username, target, XtreamCluster::Video).await
}

pub async fn user_get_series_bouquet(cfg: &Config, username: &str, target: TargetType) -> Option<String> {
    user_get_cluster_bouquet(cfg, username, target, XtreamCluster::Series).await
}

/// Returns the allowed M3U group names for `username` in `cluster`, or `None` when no bouquet
/// file restricts the user.
pub async fn user_get_m3u_bouquet_filter(
    config: &Config,
    username: &str,
    cluster: XtreamCluster,
) -> Option<HashSet<String>> {
    let bouquet_categories = user_get_cluster_bouquet(config, username, TargetType::M3u, cluster).await?;
    let entries = serde_json::from_str::<Vec<String>>(&bouquet_categories).unwrap_or_default();
    Some(entries.into_iter().collect())
}

/// Returns the allowed Xtream category names for `username` in `cluster`, or `None` when no
/// bouquet file restricts the user.
pub async fn user_get_xtream_bouquet_names(
    config: &Config,
    username: &str,
    cluster: XtreamCluster,
) -> Option<HashSet<Arc<str>>> {
    let bouquet_categories = user_get_cluster_bouquet(config, username, TargetType::Xtream, cluster).await?;
    let mut names = HashSet::new();
    match serde_json::from_str::<Vec<PlaylistXtreamCategory>>(&bouquet_categories) {
        Ok(entries) => {
            names.extend(entries.into_iter().map(|c| Arc::<str>::from(c.name)));
        }
        Err(err) => {
            error!("Failed to parse xtream bouquet file for user '{username}' ({cluster}): {err}");
        }
    }
    Some(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_config::{app_config_from, empty_paths};
    use shared::model::{ClusterFlags, ConfigPaths, ProxyType, ProxyUserStatus};
    use std::sync::Arc;
    use tempfile::tempdir;
    use tuliprox_core::model::Config;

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

    #[tokio::test]
    async fn save_xtream_user_bouquet_removes_existing_file_when_selection_is_none() {
        let dir = tempdir().expect("tempdir should succeed");
        let bouquet_path = user_get_live_bouquet_path(dir.path(), TargetType::Xtream);
        tokio::fs::write(&bouquet_path, "[]").await.expect("test bouquet file should be created");

        let app_config = app_config_from(Config::default(), empty_paths(), None);

        save_xtream_user_bouquet_for_target(&app_config, "target", dir.path(), XtreamCluster::Live, None)
            .await
            .expect("saving empty xtream bouquet should succeed");

        assert!(
            !file_exists_async(&bouquet_path).await,
            "xtream bouquet file should be removed when no explicit selection is stored"
        );
    }

    #[tokio::test]
    async fn user_get_xtream_bouquet_names_handles_missing_valid_and_corrupt_files() {
        let dir = tempdir().expect("tempdir should succeed");
        let config = Config { user_config_dir: Some(dir.path().to_string_lossy().into_owned()), ..Config::default() };

        // Missing file -> unrestricted (None).
        assert_eq!(user_get_xtream_bouquet_names(&config, "alice", XtreamCluster::Live).await, None);

        // Stored categories -> extracts category names regardless of stored ids.
        let user_dir = dir.path().join("alice");
        tokio::fs::create_dir_all(&user_dir).await.expect("create user dir");
        let bouquet_path = user_get_live_bouquet_path(&user_dir, TargetType::Xtream);
        let stored = vec![
            PlaylistXtreamCategory { id: 10, name: "Sports".to_string() },
            PlaylistXtreamCategory { id: 20, name: "News".to_string() },
        ];
        json_write_documents_to_file(&bouquet_path, &stored).await.expect("write bouquet");
        let expected: HashSet<Arc<str>> = [Arc::from("Sports"), Arc::from("News")].into_iter().collect();
        assert_eq!(user_get_xtream_bouquet_names(&config, "alice", XtreamCluster::Live).await, Some(expected));

        // Corrupt JSON -> fail-closed empty set rather than unrestricted None.
        tokio::fs::write(&bouquet_path, "{not-json").await.expect("write corrupt bouquet");
        assert_eq!(user_get_xtream_bouquet_names(&config, "alice", XtreamCluster::Live).await, Some(HashSet::new()));
    }

    #[tokio::test]
    async fn user_get_m3u_bouquet_filter_handles_missing_valid_and_corrupt_files() {
        let dir = tempdir().expect("tempdir should succeed");
        let config = Config { user_config_dir: Some(dir.path().to_string_lossy().into_owned()), ..Config::default() };

        // Missing file -> unrestricted (None).
        assert_eq!(user_get_m3u_bouquet_filter(&config, "alice", XtreamCluster::Live).await, None);

        // Stored group names -> returns the allowed M3U group set.
        let user_dir = dir.path().join("alice");
        tokio::fs::create_dir_all(&user_dir).await.expect("create user dir");
        let bouquet_path = user_get_live_bouquet_path(&user_dir, TargetType::M3u);
        let stored = vec!["Sports".to_string(), "News".to_string()];
        json_write_documents_to_file(&bouquet_path, &stored).await.expect("write bouquet");
        let expected: HashSet<String> = ["Sports".to_string(), "News".to_string()].into_iter().collect();
        assert_eq!(user_get_m3u_bouquet_filter(&config, "alice", XtreamCluster::Live).await, Some(expected));

        // Corrupt JSON -> fail-closed empty set rather than unrestricted None.
        tokio::fs::write(&bouquet_path, "{not-json").await.expect("write corrupt bouquet");
        assert_eq!(user_get_m3u_bouquet_filter(&config, "alice", XtreamCluster::Live).await, Some(HashSet::new()));
    }
}
