pub const FILE_EPG: &str = "epg.xml";
pub const FILE_SUFFIX_DB: &str = "db";
pub const FILE_ID_MAPPING: &str = "id_mapping.db";
pub const FILE_STRM: &str = "strm";
pub const FILE_M3U: &str = "m3u";
pub const PATH_M3U: &str = "m3u";

pub const M3U_STREAM_PATH: &str = "m3u-stream";
pub const M3U_RESOURCE_PATH: &str = "resource/m3u";
pub const EPG_RESOURCE_PATH: &str = "resource/epg";

pub const COL_CAT_LIVE: &str = "cat_live";
pub const COL_CAT_SERIES: &str = "cat_series";
pub const COL_CAT_VOD: &str = "cat_vod";

pub const USER_LIVE_BOUQUET: &str = "live_bouquet.json";
pub const USER_VOD_BOUQUET: &str = "vod_bouquet.json";
pub const USER_SERIES_BOUQUET: &str = "series_bouquet.json";
pub const USER_BOUQUET_EXCLUDE: &str = "bouquet_exclude.json";
pub const USER_XTREAM_CATEGORY_ORDER: &str = "xtream_category_order.json";
pub const USER_M3U_CATEGORY_ORDER: &str = "m3u_category_order.json";
pub const API_USER_DB_FILE: &str = "api_user.db";
pub(crate) const API_USER_REPAIR_BACKUP_PREFIX: &str = "api_user_repair_backup_";
pub const PATH_XTREAM: &str = "xtream";
pub const PATH_STALKER: &str = "stalker";
// Stalker B+Tree store base names; `stalker_file_path_for_name` appends `.{FILE_SUFFIX_DB}`.
pub const STALKER_LIVE_FILE: &str = "stalker_live";
pub const STALKER_VOD_FILE: &str = "stalker_vod";
pub const STALKER_EPISODE_FILE: &str = "stalker_episode";
pub const STALKER_SEASONS_FILE: &str = "stalker_seasons";
pub const STALKER_SERIES_ROOTS_FILE: &str = "stalker_series_roots";
pub const STALKER_EPG_FILE: &str = "stalker_epg";

pub const FILE_FAILOVER_GROUPS: &str = "failover_groups.db";
pub const FILE_FAILOVER_GROUPS_MEMBER: &str = "failover_groups.member.db";
pub const FILE_FAILOVER_GROUPS_ALIAS: &str = "failover_groups.alias.db";
pub const FILE_FAILOVER_GROUPS_CATALOG: &str = "failover_groups.catalog.db";
pub const FILE_FAILOVER_GROUPS_META: &str = "failover_groups.meta.json";
pub const FILE_PROVIDER_ACCOUNT_INFO: &str = "provider_account_info.db";
pub const TARGET_ANALYTICS_FILE: &str = "analytics.json";
pub const TARGET_MUSIC_TRACKS_FILE: &str = "music_tracks.json";
pub const TARGET_ANALYTICS_UNMAPPED_FILE: &str = "analytics_unmapped.csv";
pub const TARGET_ANALYTICS_CATCHUP_WITHOUT_EPG_FILE: &str = "analytics_catchup_without_epg.csv";
pub const TARGET_ANALYTICS_CATCHUP_LOSS_FILE: &str = "analytics_catchup_loss.csv";
