use crate::{api_user_recovery::ApiUserRepository, storage_const, xtream_get_playlist_categories, BPlusTree};
use chrono::Local;
use log::{error, warn};
use shared::model::{
    ClusterFlags, PlaylistBouquetDto, PlaylistClusterBouquetDto, PlaylistClusterCategoryOrderDto, ProxyType,
    ProxyUserStatus, TargetBouquetMode, TargetType, UserCategoryOrder, XtreamCluster,
};
use std::{
    collections::{HashMap, HashSet},
    io::Error,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::task;
use tuliprox_core::{
    model::{
        AppConfig, Config, NetworkAccess, PlaylistXtreamCategory, ProxyByNetwork, ProxyUserCredentials, TargetUser,
    },
    utils,
    utils::write_json_atomic,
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
    // Appended last: MessagePack encodes fields positionally, so the
    // trailing slot stays readable for rows written before this field.
    // No skip attribute: a skipped field would shift the array length.
    #[serde(default)]
    pub subsonic_password: Option<String>,
    // Appended last for the same reason: rows written before this
    // field decode with a missing trailing slot as None.
    #[serde(default)]
    pub music_id: Option<String>,
    // Appended last as well; older rows decode as false.
    #[serde(default)]
    pub exp_date_from_inputs: bool,
    // Appended last as well; older rows decode as None.
    #[serde(default)]
    pub proxy_by_network: Option<Vec<shared::model::ProxyByNetworkDto>>,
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

/// Trims a music password; a blank value counts as unset, so a stored
/// blank can never act as a secret below the DTO layer.
fn normalize_subsonic_password(value: Option<&String>) -> Option<String> {
    value.map(|raw| raw.as_str().trim()).filter(|trimmed| !trimmed.is_empty()).map(str::to_string)
}

/// Trims a music id; a blank value counts as unset.
fn normalize_music_id(value: Option<&String>) -> Option<String> { normalize_subsonic_password(value) }

impl StoredProxyUserCredentials {
    fn from(proxy: &ProxyUserCredentials, target_name: &str) -> Self {
        Self {
            target: String::from(target_name),
            username: proxy.username.clone(),
            password: proxy.password.clone(),
            token: proxy.token.clone(),
            // Persist the configured proxy, never a per-request effective one.
            proxy: proxy.raw_proxy.unwrap_or(proxy.proxy),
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
            subsonic_password: normalize_subsonic_password(proxy.subsonic_password.as_ref()),
            music_id: normalize_music_id(proxy.music_id.as_ref()),
            exp_date_from_inputs: proxy.exp_date_from_inputs,
            proxy_by_network: if proxy.proxy_by_network.is_empty() {
                None
            } else {
                Some(proxy.proxy_by_network.iter().map(Into::into).collect())
            },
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
            subsonic_password: normalize_subsonic_password(stored.subsonic_password.as_ref()),
            music_id: normalize_music_id(stored.music_id.as_ref()),
            exp_date_from_inputs: stored.exp_date_from_inputs,
            proxy_by_network: stored
                .proxy_by_network
                .as_ref()
                .map(|rules| rules.iter().map(ProxyByNetwork::from).filter(|rule| !rule.networks.is_empty()).collect())
                .unwrap_or_default(),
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
            let mut store_user: StoredProxyUserCredentials =
                StoredProxyUserCredentials::from(user, &target_user.target);
            // A row without a music id never overwrites a stored id:
            // the startup merge keeps the identity already in the tree.
            if normalize_music_id(store_user.music_id.as_ref()).is_none() {
                let existing_id =
                    user_tree.query(&user.username).and_then(|stored| normalize_music_id(stored.music_id.as_ref()));
                if let Some(music_id) = existing_id {
                    store_user.music_id = Some(music_id);
                }
            }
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

/// Sets `music_id` only on stored rows that have none, matched by
/// target and username. Every other field and row stays untouched,
/// and a row that already carries an id keeps it. Returns the final
/// `(target, username, music_id)` for each assignment whose row
/// exists; assignments without a stored row come back missing.
pub async fn set_missing_music_ids(
    cfg: &AppConfig,
    assignments: &[(String, String, String)],
) -> Result<Vec<(String, String, String)>, Error> {
    let path = get_api_user_db_path(cfg);
    let write_lock = cfg.file_locks.write_lock(&path).await;
    let cfg_for_open = cfg.clone();
    let assignments = assignments.to_vec();
    let result = task::spawn_blocking(move || -> Result<Vec<(String, String, String)>, Error> {
        let mut repository = open_api_user_repository(&cfg_for_open)?;
        let mut entries = repository.load()?;
        let wanted: HashMap<(&str, &str), &str> = assignments
            .iter()
            .map(|(target, username, music_id)| ((target.as_str(), username.as_str()), music_id.as_str()))
            .collect();
        let mut applied: Vec<(String, String, String)> = Vec::new();
        let mut changed = false;
        for (username, stored) in &mut entries {
            let Some(music_id) = wanted.get(&(stored.target.as_str(), username.as_str())) else { continue };
            if let Some(existing) = normalize_music_id(stored.music_id.as_ref()) {
                applied.push((stored.target.clone(), username.clone(), existing));
            } else {
                stored.music_id = Some((*music_id).to_string());
                applied.push((stored.target.clone(), username.clone(), (*music_id).to_string()));
                changed = true;
            }
        }
        if changed {
            repository.commit(entries)?;
        }
        Ok(applied)
    })
    .await
    .map_err(|err| Error::other(format!("Failed to set music ids: {err}")))?;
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

pub fn user_get_whitelist_path(user_storage_path: &Path, target: TargetType, cluster: XtreamCluster) -> PathBuf {
    let file_name = match cluster {
        XtreamCluster::Live => storage_const::USER_LIVE_BOUQUET,
        XtreamCluster::Video => storage_const::USER_VOD_BOUQUET,
        XtreamCluster::Series => storage_const::USER_SERIES_BOUQUET,
    };
    user_storage_path.join(format!("{}_{file_name}", target.to_string().to_lowercase()))
}

pub fn user_get_blacklist_path(user_storage_path: &Path, target: TargetType) -> PathBuf {
    user_storage_path.join(format!("{}_{}", target.to_string().to_lowercase(), storage_const::USER_BOUQUET_EXCLUDE))
}

const USER_BOUQUET_CLUSTERS: [XtreamCluster; 3] = [XtreamCluster::Live, XtreamCluster::Video, XtreamCluster::Series];

const fn cluster_bouquet(bouquet: &PlaylistClusterBouquetDto, cluster: XtreamCluster) -> Option<&Vec<String>> {
    match cluster {
        XtreamCluster::Live => bouquet.live.as_ref(),
        XtreamCluster::Video => bouquet.vod.as_ref(),
        XtreamCluster::Series => bouquet.series.as_ref(),
    }
}

fn set_cluster_bouquet(bouquet: &mut PlaylistClusterBouquetDto, cluster: XtreamCluster, names: Vec<String>) {
    match cluster {
        XtreamCluster::Live => bouquet.live = Some(names),
        XtreamCluster::Video => bouquet.vod = Some(names),
        XtreamCluster::Series => bouquet.series = Some(names),
    }
}

async fn remove_file_if_exists(path: &Path) -> Result<(), Error> {
    match tokio::fs::remove_file(path).await {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

async fn write_json_file_atomic<T: serde::Serialize>(path: &Path, value: &T) -> Result<(), Error> {
    let content = serde_json::to_vec(value).map_err(Error::other)?;
    write_json_atomic(path, &content).await
}

/// Writes the whitelist file of one cluster. Xtream files hold category objects; the id
/// comes from the published target when it is known and is informational only, because
/// readers match by name. M3U files hold plain group names. An empty selection removes the
/// file and leaves the cluster unrestricted.
async fn save_user_whitelist_cluster(
    app_config: &AppConfig,
    target_name: &str,
    storage_path: &Path,
    target: TargetType,
    cluster: XtreamCluster,
    selection: Option<&Vec<String>>,
) -> Result<(), Error> {
    let path = user_get_whitelist_path(storage_path, target, cluster);
    let Some(selection) = selection.filter(|selection| !selection.is_empty()) else {
        return remove_file_if_exists(&path).await;
    };
    if target == TargetType::Xtream {
        let category_ids: HashMap<String, u32> = xtream_get_playlist_categories(app_config, target_name, cluster)
            .await
            .map(|categories| categories.into_iter().map(|category| (category.name, category.id)).collect())
            .unwrap_or_default();
        let categories: Vec<PlaylistXtreamCategory> = selection
            .iter()
            .map(|name| PlaylistXtreamCategory {
                id: category_ids.get(name).copied().unwrap_or_default(),
                name: name.clone(),
            })
            .collect();
        write_json_file_atomic(&path, &categories).await
    } else {
        write_json_file_atomic(&path, selection).await
    }
}

/// Persists one output. The blacklist is one file that takes precedence over the per-cluster
/// whitelist files, so creating or removing it switches the mode for all clusters in one step.
/// Blacklist: the file is written atomically first, then the whitelist files are removed.
/// Whitelist: the whitelist files are written first, then the blacklist file is removed.
/// An interrupted save therefore leaves the complete old or the complete new bouquet.
async fn save_user_bouquet_for_target(
    app_config: &AppConfig,
    target_name: &str,
    storage_path: &Path,
    target: TargetType,
    mode: TargetBouquetMode,
    bouquet: Option<&PlaylistClusterBouquetDto>,
) -> Result<(), Error> {
    let blacklist_path = user_get_blacklist_path(storage_path, target);
    // Saves of one output are serialized and readers hold the read side, so a reader never
    // sees a half-applied save and an overlapping save cannot remove the files of another.
    let _guard = app_config.file_locks.write_lock(&blacklist_path).await;
    match mode {
        TargetBouquetMode::Blacklist => {
            let mut excluded = PlaylistClusterBouquetDto::default();
            for cluster in USER_BOUQUET_CLUSTERS {
                let mut names = bouquet.and_then(|b| cluster_bouquet(b, cluster)).cloned().unwrap_or_default();
                names.sort_unstable();
                names.dedup();
                set_cluster_bouquet(&mut excluded, cluster, names);
            }
            write_json_file_atomic(&blacklist_path, &excluded).await?;
            // The blacklist is active now; leftover whitelist files are ignored by readers.
            for cluster in USER_BOUQUET_CLUSTERS {
                let path = user_get_whitelist_path(storage_path, target, cluster);
                if let Err(err) = remove_file_if_exists(&path).await {
                    warn!("Failed to remove superseded bouquet file {}: {err}", path.display());
                }
            }
        }
        TargetBouquetMode::Whitelist => {
            for cluster in USER_BOUQUET_CLUSTERS {
                let selection = bouquet.and_then(|b| cluster_bouquet(b, cluster));
                save_user_whitelist_cluster(app_config, target_name, storage_path, target, cluster, selection).await?;
            }
            remove_file_if_exists(&blacklist_path).await?;
        }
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
        if let Some(order) = bouquet.xtream_order.as_ref() {
            save_user_category_order(app_config, &storage_path, TargetType::Xtream, order).await?;
        }
        if let Some(order) = bouquet.m3u_order.as_ref() {
            save_user_category_order(app_config, &storage_path, TargetType::M3u, order).await?;
        }
        Ok(())
    } else {
        Err(Error::new(std::io::ErrorKind::NotFound, format!("User config path not found for user {username}")))
    }
}

/// Reads a bouquet file: `Ok(None)` when it does not exist or holds no value, an error for
/// any other read failure.
async fn load_user_bouquet_from_file(file: &Path) -> Result<Option<String>, Error> {
    match tokio::fs::read_to_string(file).await {
        Ok(content) => Ok(Some(content).filter(|content| !(content.is_empty() || content == "null"))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(Error::new(err.kind(), format!("failed to read {}: {err}", file.display()))),
    }
}

/// Parses a whitelist file. Xtream files hold category objects, M3U files plain names.
fn parse_user_whitelist(content: &str, target: TargetType) -> serde_json::Result<Vec<String>> {
    if target == TargetType::Xtream {
        serde_json::from_str::<Vec<PlaylistXtreamCategory>>(content)
            .map(|categories| categories.into_iter().map(|c| c.name).collect())
    } else {
        serde_json::from_str::<Vec<String>>(content)
    }
}

/// Reads the bouquet of one output under the read side of its save lock. Clusters without a
/// stored list or with an empty list are unset, which means unrestricted.
async fn read_user_bouquet(
    app_config: &AppConfig,
    storage_path: &Path,
    target: TargetType,
    clusters: &[XtreamCluster],
) -> Result<(TargetBouquetMode, PlaylistClusterBouquetDto), Error> {
    let blacklist_path = user_get_blacklist_path(storage_path, target);
    let _guard = app_config.file_locks.read_lock(&blacklist_path).await;
    let mut groups = PlaylistClusterBouquetDto::default();
    if let Some(content) = load_user_bouquet_from_file(&blacklist_path).await? {
        let excluded: PlaylistClusterBouquetDto = serde_json::from_str(&content)
            .map_err(|err| Error::other(format!("invalid {target} bouquet exclude file: {err}")))?;
        for &cluster in clusters {
            if let Some(names) = cluster_bouquet(&excluded, cluster).filter(|names| !names.is_empty()) {
                set_cluster_bouquet(&mut groups, cluster, names.clone());
            }
        }
        return Ok((TargetBouquetMode::Blacklist, groups));
    }
    for &cluster in clusters {
        let Some(content) =
            load_user_bouquet_from_file(&user_get_whitelist_path(storage_path, target, cluster)).await?
        else {
            continue;
        };
        let names = parse_user_whitelist(&content, target)
            .map_err(|err| Error::other(format!("invalid {target} {cluster} bouquet file: {err}")))?;
        if !names.is_empty() {
            set_cluster_bouquet(&mut groups, cluster, names);
        }
    }
    Ok((TargetBouquetMode::Whitelist, groups))
}

/// Returns the stored mode and groups of `target` for the bouquet editor, `Ok(None)` when the
/// user has no storage directory, and an error when a bouquet file cannot be read, so that
/// the editor does not offer to overwrite a selection it could not show.
pub async fn load_user_bouquet(
    app_config: &AppConfig,
    username: &str,
    target: TargetType,
) -> Result<Option<(TargetBouquetMode, PlaylistClusterBouquetDto)>, Error> {
    let storage_path = get_user_storage_path(&app_config.config.load(), username).filter(|path| path.exists());
    let Some(storage_path) = storage_path else {
        return Ok(None);
    };
    read_user_bouquet(app_config, &storage_path, target, &USER_BOUQUET_CLUSTERS).await.map(Some)
}

pub fn user_get_category_order_path(storage_path: &Path, target: TargetType) -> PathBuf {
    let file_name = if target == TargetType::M3u {
        storage_const::USER_M3U_CATEGORY_ORDER
    } else {
        storage_const::USER_XTREAM_CATEGORY_ORDER
    };
    storage_path.join(file_name)
}

/// Stores the category order of one output; an order without any cluster removes the file.
/// Writers are serialized, so a slower save cannot restore an order that a later save removed.
async fn save_user_category_order(
    app_config: &AppConfig,
    storage_path: &Path,
    target: TargetType,
    order: &PlaylistClusterCategoryOrderDto,
) -> Result<(), Error> {
    let path = user_get_category_order_path(storage_path, target);
    let _guard = app_config.file_locks.write_lock(&path).await;
    if order.is_empty() {
        remove_file_if_exists(&path).await
    } else {
        write_json_file_atomic(&path, order).await
    }
}

async fn read_user_category_order(
    app_config: &AppConfig,
    storage_path: &Path,
    target: TargetType,
) -> Result<Option<PlaylistClusterCategoryOrderDto>, Error> {
    let path = user_get_category_order_path(storage_path, target);
    let _guard = app_config.file_locks.read_lock(&path).await;
    let Some(content) = load_user_bouquet_from_file(&path).await? else {
        return Ok(None);
    };
    serde_json::from_str(&content).map(Some).map_err(|err| Error::other(format!("invalid category order file: {err}")))
}

/// Returns the stored category order of one output for the bouquet editor, and an error
/// when the file cannot be read, so that the editor does not offer to overwrite it.
pub async fn load_user_category_order(
    app_config: &AppConfig,
    username: &str,
    target: TargetType,
) -> Result<Option<PlaylistClusterCategoryOrderDto>, Error> {
    let Some(storage_path) = get_user_storage_path(&app_config.config.load(), username) else {
        return Ok(None);
    };
    read_user_category_order(app_config, &storage_path, target).await
}

/// Removes the stored category orders of both outputs, so a new user with the same name
/// does not inherit them. A missing storage directory is not an error.
pub async fn delete_user_category_orders(app_config: &AppConfig, username: &str) -> Result<(), Error> {
    let Some(storage_path) = get_user_storage_path(&app_config.config.load(), username) else {
        return Ok(());
    };
    for target in [TargetType::Xtream, TargetType::M3u] {
        let path = user_get_category_order_path(&storage_path, target);
        let _guard = app_config.file_locks.write_lock(&path).await;
        remove_file_if_exists(&path).await?;
    }
    Ok(())
}

/// Returns the category order of `username` for `cluster` of one output, or `None` for the
/// provider order. An unreadable file falls back to the provider order: the order restricts nothing.
pub async fn user_get_category_order(
    app_config: &AppConfig,
    username: &str,
    target: TargetType,
    cluster: XtreamCluster,
) -> Option<UserCategoryOrder> {
    let storage_path = get_user_storage_path(&app_config.config.load(), username)?;
    match read_user_category_order(app_config, &storage_path, target).await {
        Ok(order) => order.and_then(|order| match cluster {
            XtreamCluster::Live => order.live,
            XtreamCluster::Video => order.vod,
            XtreamCluster::Series => order.series,
        }),
        Err(err) => {
            error!("Failed to read category order of user '{username}': {err}");
            None
        }
    }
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

    fn from_names(mode: TargetBouquetMode, names: Vec<String>) -> Option<Self> {
        (!names.is_empty()).then(|| Self { mode, names: names.into_iter().map(Arc::from).collect() })
    }

    /// Whether the names are the allowed ones, and the names in alphabetical order.
    pub(crate) fn rule(&self) -> (bool, Vec<&str>) {
        let mut names: Vec<&str> = self.names.iter().map(AsRef::as_ref).collect();
        names.sort_unstable();
        (self.mode == TargetBouquetMode::Whitelist, names)
    }

    fn deny_all() -> Self { Self { mode: TargetBouquetMode::Whitelist, names: HashSet::new() } }
}

/// Returns the group filter of `username` for `cluster`, or `None` when no bouquet restricts
/// the user. An empty list restricts nothing; an unreadable bouquet file lets no group pass.
pub async fn user_get_bouquet_filter(
    app_config: &AppConfig,
    username: &str,
    target: TargetType,
    cluster: XtreamCluster,
) -> Option<UserBouquetFilter> {
    let storage_path = get_user_storage_path(&app_config.config.load(), username)?;
    match read_user_bouquet(app_config, &storage_path, target, &[cluster]).await {
        Ok((mode, groups)) => {
            UserBouquetFilter::from_names(mode, cluster_bouquet(&groups, cluster).cloned().unwrap_or_default())
        }
        Err(err) => {
            error!("Failed to read {target} bouquet of user '{username}' ({cluster}): {err}");
            Some(UserBouquetFilter::deny_all())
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
            subsonic_password: None,
            music_id: None,
            exp_date_from_inputs: false,
            proxy_by_network: vec![],
        }
    }

    #[test]
    fn stored_credentials_round_trip_subsonic_password_positionally() {
        let mut credential = make_test_credential("keyuser", ProxyUserStatus::Active);
        credential.subsonic_password = Some("pass-123".to_string());
        credential.music_id = Some("id-123".to_string());
        credential.exp_date_from_inputs = true;
        credential.proxy_by_network = vec![tuliprox_core::model::ProxyByNetwork {
            networks: vec!["192.168.0.0/16".parse().expect("network"), "fd00::/8".parse().expect("network")],
            proxy: ProxyType::Redirect,
        }];
        let stored = StoredProxyUserCredentials::from(&credential, "target_a");
        assert_eq!(stored.subsonic_password.as_deref(), Some("pass-123"));
        assert_eq!(stored.music_id.as_deref(), Some("id-123"));
        assert_eq!(stored.proxy_by_network.as_ref().map(Vec::len), Some(1));

        let encoded = rmp_serde::to_vec(&stored).expect("encode stored credentials");
        let decoded: StoredProxyUserCredentials = rmp_serde::from_slice(&encoded).expect("decode stored credentials");
        assert_eq!(decoded.username, "keyuser");
        assert_eq!(decoded.subsonic_password.as_deref(), Some("pass-123"));
        assert_eq!(decoded.music_id.as_deref(), Some("id-123"));

        let restored = StoredProxyUserCredentials::to(&decoded);
        assert_eq!(restored.subsonic_password.as_deref(), Some("pass-123"));
        assert_eq!(restored.music_id.as_deref(), Some("id-123"));
        assert!(restored.exp_date_from_inputs);
        assert_eq!(restored.proxy_by_network.len(), 1);
        assert_eq!(restored.proxy_by_network[0].proxy, ProxyType::Redirect);
        assert_eq!(restored.proxy_by_network[0].networks.len(), 2);
        assert_eq!(restored.effective_proxy("192.168.1.20".parse().ok()), ProxyType::Redirect);
        assert_eq!(restored.effective_proxy("203.0.113.9".parse().ok()), ProxyType::Reverse(None));
    }

    #[test]
    fn stored_credentials_decode_row_without_music_id() {
        #[derive(serde::Serialize)]
        struct LegacyStoredProxyUserCredentials {
            target: String,
            username: String,
            password: String,
            token: Option<String>,
            proxy: ProxyType,
            server: Option<String>,
            epg_timeshift: Option<String>,
            epg_request_timeshift: Option<String>,
            created_at: Option<i64>,
            exp_date: Option<i64>,
            max_connections: Option<u32>,
            status: Option<ProxyUserStatus>,
            output_clusters: ClusterFlags,
            ui_enabled: bool,
            comment: Option<String>,
            priority: Option<i8>,
            soft_connections: Option<u16>,
            soft_priority: Option<i8>,
            #[serde(default)]
            network_access: Option<shared::model::NetworkAccessDto>,
            #[serde(default)]
            plan: Option<String>,
            #[serde(default)]
            filter: Option<String>,
            #[serde(default, with = "crate::user_repository::named_player_features")]
            player_features: Option<shared::model::PlayerFeaturesDto>,
            subsonic_password: Option<String>,
        }

        let legacy = LegacyStoredProxyUserCredentials {
            target: "target_a".to_string(),
            username: "alice".to_string(),
            password: "secret".to_string(),
            token: None,
            proxy: ProxyType::Reverse(None),
            server: None,
            epg_timeshift: None,
            epg_request_timeshift: None,
            created_at: None,
            exp_date: None,
            max_connections: Some(3),
            status: Some(ProxyUserStatus::Active),
            output_clusters: ClusterFlags::all(),
            ui_enabled: true,
            comment: None,
            priority: None,
            soft_connections: None,
            soft_priority: None,
            network_access: None,
            plan: Some("premium".to_string()),
            filter: None,
            player_features: None,
            subsonic_password: Some("pass-123".to_string()),
        };

        let encoded = rmp_serde::to_vec(&legacy).expect("encode legacy row");
        let decoded: StoredProxyUserCredentials =
            rmp_serde::from_slice(&encoded).expect("decode legacy row without music_id");
        assert_eq!(decoded.music_id, None, "missing trailing field decodes as None");
        assert!(!decoded.exp_date_from_inputs, "missing trailing field decodes as false");
        assert_eq!(decoded.subsonic_password.as_deref(), Some("pass-123"));
        assert_eq!(decoded.username, "alice");
        assert_eq!(decoded.plan.as_deref(), Some("premium"));

        let restored = StoredProxyUserCredentials::to(&decoded);
        assert_eq!(restored.music_id, None);
        assert_eq!(restored.subsonic_password.as_deref(), Some("pass-123"));
    }

    #[test]
    fn stored_credentials_decode_row_written_before_proxy_by_network() {
        // The 25-field row as written before proxy_by_network existed.
        #[derive(serde::Serialize)]
        struct LegacyStoredProxyUserCredentials {
            target: String,
            username: String,
            password: String,
            token: Option<String>,
            proxy: ProxyType,
            server: Option<String>,
            epg_timeshift: Option<String>,
            epg_request_timeshift: Option<String>,
            created_at: Option<i64>,
            exp_date: Option<i64>,
            max_connections: Option<u32>,
            status: Option<ProxyUserStatus>,
            output_clusters: ClusterFlags,
            ui_enabled: bool,
            comment: Option<String>,
            priority: Option<i8>,
            soft_connections: Option<u16>,
            soft_priority: Option<i8>,
            #[serde(default)]
            network_access: Option<shared::model::NetworkAccessDto>,
            #[serde(default)]
            plan: Option<String>,
            #[serde(default)]
            filter: Option<String>,
            #[serde(default, with = "crate::user_repository::named_player_features")]
            player_features: Option<shared::model::PlayerFeaturesDto>,
            subsonic_password: Option<String>,
            music_id: Option<String>,
            exp_date_from_inputs: bool,
        }

        let legacy = LegacyStoredProxyUserCredentials {
            target: "target_a".to_string(),
            username: "alice".to_string(),
            password: "secret".to_string(),
            token: Some("tok-1".to_string()),
            proxy: ProxyType::Reverse(None),
            server: Some("default".to_string()),
            epg_timeshift: None,
            epg_request_timeshift: None,
            created_at: None,
            exp_date: Some(1_672_705_545),
            max_connections: Some(3),
            status: Some(ProxyUserStatus::Active),
            output_clusters: ClusterFlags::all(),
            ui_enabled: true,
            comment: Some("note".to_string()),
            priority: Some(-2),
            soft_connections: Some(2),
            soft_priority: Some(-3),
            network_access: None,
            plan: Some("premium".to_string()),
            filter: Some("filter-raw".to_string()),
            player_features: None,
            subsonic_password: Some("pass-123".to_string()),
            music_id: Some("id-123".to_string()),
            exp_date_from_inputs: true,
        };

        let encoded = rmp_serde::to_vec(&legacy).expect("encode legacy row");
        let decoded: StoredProxyUserCredentials =
            rmp_serde::from_slice(&encoded).expect("decode legacy row without proxy_by_network");
        assert_eq!(decoded.proxy_by_network, None, "missing trailing field decodes as None");
        assert_eq!(decoded.username, "alice");
        assert_eq!(decoded.password, "secret");
        assert_eq!(decoded.proxy, ProxyType::Reverse(None));
        assert_eq!(decoded.plan.as_deref(), Some("premium"));
        assert_eq!(decoded.subsonic_password.as_deref(), Some("pass-123"));
        assert_eq!(decoded.music_id.as_deref(), Some("id-123"));
        assert!(decoded.exp_date_from_inputs);

        let restored = StoredProxyUserCredentials::to(&decoded);
        assert_eq!(restored.username, "alice");
        assert_eq!(restored.proxy_by_network, Vec::new());
        assert!(restored.exp_date_from_inputs);
        assert_eq!(restored.effective_proxy("192.168.1.20".parse().ok()), ProxyType::Reverse(None));
    }

    #[tokio::test]
    async fn set_missing_music_ids_fills_only_blank_rows_and_keeps_other_fields() {
        let dir = tempdir().expect("tempdir");
        let paths = ConfigPaths { config_path: dir.path().to_string_lossy().into_owned(), ..empty_paths() };
        let cfg = app_config_from(Config::default(), paths, None);
        let mut alice = make_test_credential("alice", ProxyUserStatus::Active);
        alice.password = "alicepass".to_string();
        let mut bob = make_test_credential("bob", ProxyUserStatus::Active);
        bob.password = "bobpass".to_string();
        bob.music_id = Some("bob-id".to_string());
        let users = vec![TargetUser { target: "main".to_string(), credentials: vec![Arc::new(alice), Arc::new(bob)] }];
        store_api_user(&cfg, &users).await.expect("seed user db");

        let assignments = vec![
            ("main".to_string(), "alice".to_string(), "alice-new-id".to_string()),
            ("main".to_string(), "bob".to_string(), "bob-other-id".to_string()),
            ("main".to_string(), "missing".to_string(), "missing-id".to_string()),
        ];
        let mut applied = set_missing_music_ids(&cfg, &assignments).await.expect("set missing music ids");
        applied.sort();
        assert_eq!(
            applied,
            vec![
                ("main".to_string(), "alice".to_string(), "alice-new-id".to_string()),
                ("main".to_string(), "bob".to_string(), "bob-id".to_string()),
            ],
            "only existing rows come back, and a stored id wins over the assignment"
        );

        let stored = load_api_user(&cfg).await.expect("user db loads");
        let stored_alice = stored
            .iter()
            .flat_map(|target| target.credentials.iter())
            .find(|cred| cred.username == "alice")
            .expect("alice in db");
        assert_eq!(stored_alice.music_id.as_deref(), Some("alice-new-id"));
        assert_eq!(stored_alice.password, "alicepass", "every other field stays untouched");
        assert_eq!(stored_alice.token.as_deref(), Some("Test"), "every other field stays untouched");
        let stored_bob = stored
            .iter()
            .flat_map(|target| target.credentials.iter())
            .find(|cred| cred.username == "bob")
            .expect("bob in db");
        assert_eq!(stored_bob.music_id.as_deref(), Some("bob-id"), "a stored id is never overwritten");
        assert_eq!(stored_bob.password, "bobpass");
    }

    #[test]
    fn stored_conversions_trim_subsonic_password_and_map_blank_to_none() {
        let mut credential = make_test_credential("keyuser", ProxyUserStatus::Active);
        credential.subsonic_password = Some("  pass-123  ".to_string());
        let stored = StoredProxyUserCredentials::from(&credential, "target_a");
        assert_eq!(stored.subsonic_password.as_deref(), Some("pass-123"));
        assert_eq!(StoredProxyUserCredentials::to(&stored).subsonic_password.as_deref(), Some("pass-123"));

        let mut stored_blank = stored.clone();
        stored_blank.subsonic_password = Some("   ".to_string());
        assert_eq!(StoredProxyUserCredentials::to(&stored_blank).subsonic_password, None);

        credential.subsonic_password = Some(String::new());
        assert_eq!(StoredProxyUserCredentials::from(&credential, "target_a").subsonic_password, None);
        credential.subsonic_password = Some("   ".to_string());
        assert_eq!(StoredProxyUserCredentials::from(&credential, "target_a").subsonic_password, None);
    }

    #[test]
    fn stored_credentials_decode_row_without_subsonic_password() {
        #[derive(serde::Serialize)]
        struct LegacyStoredProxyUserCredentials {
            target: String,
            username: String,
            password: String,
            token: Option<String>,
            proxy: ProxyType,
            server: Option<String>,
            epg_timeshift: Option<String>,
            epg_request_timeshift: Option<String>,
            created_at: Option<i64>,
            exp_date: Option<i64>,
            max_connections: Option<u32>,
            status: Option<ProxyUserStatus>,
            output_clusters: ClusterFlags,
            ui_enabled: bool,
            comment: Option<String>,
            priority: Option<i8>,
            soft_connections: Option<u16>,
            soft_priority: Option<i8>,
            #[serde(default)]
            network_access: Option<shared::model::NetworkAccessDto>,
            #[serde(default)]
            plan: Option<String>,
            #[serde(default)]
            filter: Option<String>,
            #[serde(default, with = "crate::user_repository::named_player_features")]
            player_features: Option<shared::model::PlayerFeaturesDto>,
        }

        let legacy = LegacyStoredProxyUserCredentials {
            target: "target_a".to_string(),
            username: "alice".to_string(),
            password: "secret".to_string(),
            token: Some("tok-1".to_string()),
            proxy: ProxyType::Reverse(None),
            server: Some("default".to_string()),
            epg_timeshift: None,
            epg_request_timeshift: None,
            created_at: None,
            exp_date: Some(1_672_705_545),
            max_connections: Some(3),
            status: Some(ProxyUserStatus::Active),
            output_clusters: ClusterFlags::all(),
            ui_enabled: true,
            comment: Some("note".to_string()),
            priority: Some(-2),
            soft_connections: Some(2),
            soft_priority: Some(-3),
            network_access: None,
            plan: Some("premium".to_string()),
            filter: Some("filter-raw".to_string()),
            player_features: Some(shared::model::PlayerFeaturesDto { api_enabled: Some(true), ..Default::default() }),
        };

        let encoded = rmp_serde::to_vec(&legacy).expect("encode legacy row");
        let decoded: StoredProxyUserCredentials =
            rmp_serde::from_slice(&encoded).expect("decode legacy row without subsonic_password");
        assert_eq!(decoded.subsonic_password, None);
        assert_eq!(decoded.music_id, None);
        assert_eq!(decoded.target, "target_a");
        assert_eq!(decoded.username, "alice");
        assert_eq!(decoded.password, "secret");
        assert_eq!(decoded.token.as_deref(), Some("tok-1"));
        assert_eq!(decoded.plan.as_deref(), Some("premium"));
        assert_eq!(decoded.filter.as_deref(), Some("filter-raw"));
        assert_eq!(decoded.status, Some(ProxyUserStatus::Active));
        assert_eq!(decoded.player_features.as_ref().and_then(|features| features.api_enabled), Some(true));

        let restored = StoredProxyUserCredentials::to(&decoded);
        assert_eq!(restored.username, "alice");
        assert_eq!(restored.subsonic_password, None);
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

    fn user_bouquet_test_config(dir: &Path) -> AppConfig {
        let config = Config { user_config_dir: Some(dir.to_string_lossy().into_owned()), ..Config::default() };
        app_config_from(config, empty_paths(), None)
    }

    fn names(values: &[&str]) -> HashSet<Arc<str>> { values.iter().map(|value| Arc::from(*value)).collect() }

    fn strings(values: &[&str]) -> Vec<String> { values.iter().map(ToString::to_string).collect() }

    async fn user_dir(dir: &Path) -> PathBuf {
        let user_dir = dir.join("alice");
        tokio::fs::create_dir_all(&user_dir).await.expect("create user dir");
        user_dir
    }

    async fn write_json<T: serde::Serialize>(path: &Path, value: &T) {
        tokio::fs::write(path, serde_json::to_vec(value).expect("json")).await.expect("write test file");
    }

    #[tokio::test]
    async fn save_xtream_user_bouquet_removes_existing_file_when_selection_is_none() {
        let dir = tempdir().expect("tempdir should succeed");
        let bouquet_path = user_get_whitelist_path(dir.path(), TargetType::Xtream, XtreamCluster::Live);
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
    async fn xtream_whitelist_filter_handles_missing_valid_empty_and_corrupt_files() {
        let dir = tempdir().expect("tempdir should succeed");
        let config = user_bouquet_test_config(dir.path());

        // Missing file -> unrestricted (None).
        assert_eq!(user_get_bouquet_filter(&config, "alice", TargetType::Xtream, XtreamCluster::Live).await, None);

        // Stored categories -> extracts category names regardless of stored ids.
        let bouquet_path =
            user_get_whitelist_path(&user_dir(dir.path()).await, TargetType::Xtream, XtreamCluster::Live);
        let stored = vec![
            PlaylistXtreamCategory { id: 10, name: "Sports".to_string() },
            PlaylistXtreamCategory { id: 20, name: "News".to_string() },
        ];
        write_json(&bouquet_path, &stored).await;
        assert_eq!(
            user_get_bouquet_filter(&config, "alice", TargetType::Xtream, XtreamCluster::Live).await,
            Some(UserBouquetFilter { mode: TargetBouquetMode::Whitelist, names: names(&["Sports", "News"]) })
        );

        // An empty stored whitelist restricts nothing.
        tokio::fs::write(&bouquet_path, "[]").await.expect("write empty bouquet");
        assert_eq!(user_get_bouquet_filter(&config, "alice", TargetType::Xtream, XtreamCluster::Live).await, None);

        // Corrupt JSON -> fail-closed rather than unrestricted None.
        tokio::fs::write(&bouquet_path, "{not-json").await.expect("write corrupt bouquet");
        assert_eq!(
            user_get_bouquet_filter(&config, "alice", TargetType::Xtream, XtreamCluster::Live).await,
            Some(UserBouquetFilter::deny_all())
        );
        assert!(load_user_bouquet(&config, "alice", TargetType::Xtream).await.is_err());
    }

    #[tokio::test]
    async fn m3u_whitelist_filter_handles_missing_valid_and_corrupt_files() {
        let dir = tempdir().expect("tempdir should succeed");
        let config = user_bouquet_test_config(dir.path());

        assert_eq!(user_get_bouquet_filter(&config, "alice", TargetType::M3u, XtreamCluster::Live).await, None);

        let bouquet_path = user_get_whitelist_path(&user_dir(dir.path()).await, TargetType::M3u, XtreamCluster::Live);
        write_json(&bouquet_path, &strings(&["Sports", "News"])).await;
        assert_eq!(
            user_get_bouquet_filter(&config, "alice", TargetType::M3u, XtreamCluster::Live).await,
            Some(UserBouquetFilter { mode: TargetBouquetMode::Whitelist, names: names(&["Sports", "News"]) })
        );

        tokio::fs::write(&bouquet_path, "{not-json").await.expect("write corrupt bouquet");
        assert_eq!(
            user_get_bouquet_filter(&config, "alice", TargetType::M3u, XtreamCluster::Live).await,
            Some(UserBouquetFilter::deny_all())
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
    async fn mode_switches_replace_the_other_mode_and_keep_the_mode_without_exclusions() {
        let dir = tempdir().expect("tempdir should succeed");
        let config = user_bouquet_test_config(dir.path());
        let app_config = &config;
        let user_dir = user_dir(dir.path()).await;
        let live_whitelist = user_get_whitelist_path(&user_dir, TargetType::M3u, XtreamCluster::Live);
        let blacklist_path = user_get_blacklist_path(&user_dir, TargetType::M3u);
        write_json(&live_whitelist, &strings(&["News"])).await;

        let bouquet = PlaylistBouquetDto {
            m3u: Some(PlaylistClusterBouquetDto {
                live: Some(strings(&["Sports", "Adult", "Sports"])),
                ..Default::default()
            }),
            m3u_mode: TargetBouquetMode::Blacklist,
            ..Default::default()
        };
        save_user_bouquet(app_config, "target", "alice", &bouquet).await.expect("save blacklist");

        assert!(!file_exists_async(&live_whitelist).await, "the whitelist files of the other mode are removed");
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
            load_user_bouquet(&config, "alice", TargetType::M3u).await.expect("load"),
            Some((
                TargetBouquetMode::Blacklist,
                PlaylistClusterBouquetDto { live: Some(strings(&["Adult", "Sports"])), vod: None, series: None }
            ))
        );

        let empty_blacklist = PlaylistBouquetDto { m3u_mode: TargetBouquetMode::Blacklist, ..Default::default() };
        save_user_bouquet(app_config, "target", "alice", &empty_blacklist).await.expect("save empty blacklist");
        assert_eq!(user_get_bouquet_filter(&config, "alice", TargetType::M3u, XtreamCluster::Live).await, None);
        assert_eq!(
            load_user_bouquet(&config, "alice", TargetType::M3u).await.expect("load").map(|(mode, _)| mode),
            Some(TargetBouquetMode::Blacklist)
        );

        let whitelist = PlaylistBouquetDto {
            m3u: Some(PlaylistClusterBouquetDto { live: Some(strings(&["News"])), ..Default::default() }),
            ..Default::default()
        };
        save_user_bouquet(app_config, "target", "alice", &whitelist).await.expect("save whitelist");
        assert!(!file_exists_async(&blacklist_path).await, "the blacklist file is removed last");
        assert_eq!(
            load_user_bouquet(&config, "alice", TargetType::M3u).await.expect("load"),
            Some((
                TargetBouquetMode::Whitelist,
                PlaylistClusterBouquetDto { live: Some(strings(&["News"])), vod: None, series: None }
            ))
        );
    }

    #[tokio::test]
    async fn blacklist_file_takes_precedence_over_whitelist_files_for_every_cluster() {
        let dir = tempdir().expect("tempdir should succeed");
        let config = user_bouquet_test_config(dir.path());
        let user_dir = user_dir(dir.path()).await;
        // State of a switch to whitelist mode that stopped before it removed the blacklist.
        write_json(&user_get_whitelist_path(&user_dir, TargetType::M3u, XtreamCluster::Live), &strings(&["News"]))
            .await;
        write_json(
            &user_get_blacklist_path(&user_dir, TargetType::M3u),
            &PlaylistClusterBouquetDto {
                live: Some(strings(&["Adult"])),
                vod: Some(strings(&["Horror"])),
                series: None,
            },
        )
        .await;

        assert_eq!(
            user_get_bouquet_filter(&config, "alice", TargetType::M3u, XtreamCluster::Live).await,
            Some(UserBouquetFilter { mode: TargetBouquetMode::Blacklist, names: names(&["Adult"]) })
        );
        assert_eq!(
            user_get_bouquet_filter(&config, "alice", TargetType::M3u, XtreamCluster::Video).await,
            Some(UserBouquetFilter { mode: TargetBouquetMode::Blacklist, names: names(&["Horror"]) })
        );
        assert_eq!(
            load_user_bouquet(&config, "alice", TargetType::M3u).await.expect("load").map(|(mode, _)| mode),
            Some(TargetBouquetMode::Blacklist)
        );

        tokio::fs::write(user_get_blacklist_path(&user_dir, TargetType::M3u), "{broken").await.expect("corrupt");
        assert_eq!(
            user_get_bouquet_filter(&config, "alice", TargetType::M3u, XtreamCluster::Live).await,
            Some(UserBouquetFilter::deny_all())
        );
        assert!(load_user_bouquet(&config, "alice", TargetType::M3u).await.is_err());
    }

    #[tokio::test]
    async fn xtream_whitelist_keeps_selected_names_without_a_published_catalogue() {
        let dir = tempdir().expect("tempdir should succeed");
        let config = user_bouquet_test_config(dir.path());
        let app_config = &config;
        let user_dir = user_dir(dir.path()).await;
        write_json(&user_get_blacklist_path(&user_dir, TargetType::Xtream), &PlaylistClusterBouquetDto::default())
            .await;
        let bouquet = PlaylistBouquetDto {
            xtream: Some(PlaylistClusterBouquetDto { live: Some(strings(&["News"])), ..Default::default() }),
            ..Default::default()
        };

        save_user_bouquet(app_config, "missing-target", "alice", &bouquet).await.expect("save whitelist");

        assert_eq!(
            user_get_bouquet_filter(&config, "alice", TargetType::Xtream, XtreamCluster::Live).await,
            Some(UserBouquetFilter { mode: TargetBouquetMode::Whitelist, names: names(&["News"]) })
        );
    }

    #[tokio::test]
    async fn empty_m3u_whitelist_selection_leaves_the_cluster_unrestricted() {
        let dir = tempdir().expect("tempdir should succeed");
        let config = user_bouquet_test_config(dir.path());
        let app_config = &config;
        let bouquet = PlaylistBouquetDto {
            m3u: Some(PlaylistClusterBouquetDto { live: Some(Vec::new()), ..Default::default() }),
            ..Default::default()
        };
        save_user_bouquet(app_config, "target", "alice", &bouquet).await.expect("save whitelist");
        assert_eq!(user_get_bouquet_filter(&config, "alice", TargetType::M3u, XtreamCluster::Live).await, None);
    }

    #[tokio::test]
    async fn unreadable_bouquet_files_deny_every_group_and_fail_the_editor_load() {
        let dir = tempdir().expect("tempdir should succeed");
        let config = user_bouquet_test_config(dir.path());
        let user_dir = user_dir(dir.path()).await;
        // A directory in place of the file makes the read fail with an error other than NotFound.
        tokio::fs::create_dir(user_get_blacklist_path(&user_dir, TargetType::M3u)).await.expect("create dir");
        write_json(&user_get_whitelist_path(&user_dir, TargetType::M3u, XtreamCluster::Live), &strings(&["News"]))
            .await;

        assert_eq!(
            user_get_bouquet_filter(&config, "alice", TargetType::M3u, XtreamCluster::Live).await,
            Some(UserBouquetFilter::deny_all())
        );
        assert!(load_user_bouquet(&config, "alice", TargetType::M3u).await.is_err());

        tokio::fs::create_dir(user_get_whitelist_path(&user_dir, TargetType::Xtream, XtreamCluster::Video))
            .await
            .expect("create dir");
        assert_eq!(
            user_get_bouquet_filter(&config, "alice", TargetType::Xtream, XtreamCluster::Video).await,
            Some(UserBouquetFilter::deny_all())
        );
        assert!(load_user_bouquet(&config, "alice", TargetType::Xtream).await.is_err());
    }

    #[tokio::test]
    async fn category_order_is_saved_kept_removed_and_fails_closed_only_for_the_editor() {
        let dir = tempdir().expect("tempdir should succeed");
        let config = user_bouquet_test_config(dir.path());
        let xtream_order = PlaylistClusterCategoryOrderDto { vod: Some(UserCategoryOrder::Asc), ..Default::default() };
        let m3u_order = PlaylistClusterCategoryOrderDto {
            live: Some(UserCategoryOrder::Custom(vec!["News".to_string(), "Sports".to_string()])),
            ..Default::default()
        };
        let save_both = PlaylistBouquetDto {
            xtream_order: Some(xtream_order.clone()),
            m3u_order: Some(m3u_order.clone()),
            ..Default::default()
        };

        save_user_bouquet(&config, "target", "alice", &save_both).await.expect("save both orders");
        let user_dir = dir.path().join("alice");
        let xtream_path = user_get_category_order_path(&user_dir, TargetType::Xtream);
        let m3u_path = user_get_category_order_path(&user_dir, TargetType::M3u);
        assert_eq!(xtream_path.file_name().expect("xtream order file name"), storage_const::USER_XTREAM_CATEGORY_ORDER);
        assert_eq!(m3u_path.file_name().expect("m3u order file name"), storage_const::USER_M3U_CATEGORY_ORDER);
        assert_eq!(
            load_user_category_order(&config, "alice", TargetType::Xtream).await.expect("load xtream"),
            Some(xtream_order.clone())
        );
        assert_eq!(
            load_user_category_order(&config, "alice", TargetType::M3u).await.expect("load m3u"),
            Some(m3u_order.clone())
        );
        assert_eq!(
            user_get_category_order(&config, "alice", TargetType::Xtream, XtreamCluster::Video).await,
            Some(UserCategoryOrder::Asc)
        );
        assert_eq!(
            user_get_category_order(&config, "alice", TargetType::M3u, XtreamCluster::Live).await,
            Some(UserCategoryOrder::Custom(vec!["News".to_string(), "Sports".to_string()]))
        );
        assert_eq!(user_get_category_order(&config, "alice", TargetType::Xtream, XtreamCluster::Live).await, None);
        assert_eq!(user_get_category_order(&config, "alice", TargetType::M3u, XtreamCluster::Series).await, None);

        // A save without an order field keeps the stored order of that output.
        save_user_bouquet(&config, "target", "alice", &PlaylistBouquetDto::default())
            .await
            .expect("save without orders");
        assert_eq!(
            load_user_category_order(&config, "alice", TargetType::Xtream).await.expect("load xtream"),
            Some(xtream_order.clone())
        );
        assert_eq!(
            load_user_category_order(&config, "alice", TargetType::M3u).await.expect("load m3u"),
            Some(m3u_order.clone())
        );

        // An empty order removes only the file of its own output.
        save_user_bouquet(
            &config,
            "target",
            "alice",
            &PlaylistBouquetDto {
                xtream_order: Some(PlaylistClusterCategoryOrderDto::default()),
                ..Default::default()
            },
        )
        .await
        .expect("clear xtream order");
        assert!(!file_exists_async(&xtream_path).await);
        assert!(file_exists_async(&m3u_path).await);
        assert_eq!(
            load_user_category_order(&config, "alice", TargetType::M3u).await.expect("load m3u"),
            Some(m3u_order.clone())
        );

        save_user_bouquet(
            &config,
            "target",
            "alice",
            &PlaylistBouquetDto {
                xtream_order: Some(xtream_order.clone()),
                m3u_order: Some(PlaylistClusterCategoryOrderDto::default()),
                ..Default::default()
            },
        )
        .await
        .expect("clear m3u order");
        assert!(file_exists_async(&xtream_path).await);
        assert!(!file_exists_async(&m3u_path).await);

        // An unreadable file fails closed only for its own output; the playback
        // readers fall back to the provider order.
        save_user_bouquet(
            &config,
            "target",
            "alice",
            &PlaylistBouquetDto { m3u_order: Some(m3u_order.clone()), ..Default::default() },
        )
        .await
        .expect("save m3u order again");
        tokio::fs::write(&m3u_path, "{broken").await.expect("corrupt m3u order");
        assert!(load_user_category_order(&config, "alice", TargetType::M3u).await.is_err());
        assert_eq!(user_get_category_order(&config, "alice", TargetType::M3u, XtreamCluster::Live).await, None);
        assert_eq!(
            load_user_category_order(&config, "alice", TargetType::Xtream).await.expect("load xtream"),
            Some(xtream_order)
        );

        delete_user_category_orders(&config, "alice").await.expect("delete orders");
        assert!(!file_exists_async(&xtream_path).await);
        assert!(!file_exists_async(&m3u_path).await);
        assert_eq!(load_user_category_order(&config, "alice", TargetType::M3u).await.expect("load m3u"), None);
    }
}
