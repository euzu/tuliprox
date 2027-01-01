mod error_macros;
mod storage;
mod target_id_mapping;
#[cfg(test)]
pub(crate) mod test_config;
// A B+Tree-backed IPv4 lookup and a CLI dumper for the repository's databases.
// Both read repository storage directly, so they belong here rather than in
// `utils`, which must not depend on this layer.
mod alias_repository;
mod api_user_recovery;
pub mod channel_order_repository;
mod db_cli;
mod db_viewer;
mod epg_group_index;
mod epg_repository;
pub mod failover_group_repository;
mod failover_repository;
mod geoip;
mod guide_visibility;
mod imdb;
mod item_stream;
mod library_repository;
mod lineup_guide_index;
mod list_delta;
mod list_state;
mod live_stream_metadata_repository;
mod m3u_playlist_iterator;
mod m3u_repository;
mod metadata_retry_record;
mod network_access;
mod playlist_backend;
pub mod playlist_cache_loader;
mod playlist_items;
pub mod playlist_mem_cache;
mod playlist_repository;
mod playlist_scratch;
mod playlist_source;
mod playlist_stream;
pub mod provider_account_info_repository;
mod provider_dns_repository;
mod qos_snapshot_repository;
pub mod raw_group_catalog_repository;
pub mod recording_repository;
pub mod recording_rule_repository;
pub mod stalker_generation_repository;
pub mod stalker_repository;
mod startup_migration;
pub mod storage_const;
mod stream_codec_repository;
mod stream_history;
mod strm_repository;
pub mod target_bouquet_repository;
pub mod token_revocations;
mod user_db_repair;
mod user_repository;
mod vod_catchup;
mod xtream_guide_movies;
mod xtream_playlist_iterator;
mod xtream_repository;

pub use alias_repository::*;
pub use channel_order_repository::*;
pub use db_cli::{run_database_command, DatabaseCommand};
pub use db_viewer::*;
pub use epg_group_index::*;
pub use epg_repository::*;
pub use failover_group_repository::*;
pub use failover_repository::*;
pub use geoip::*;
pub use imdb::*;
pub use library_repository::*;
pub use lineup_guide_index::*;
pub use list_delta::*;
pub use live_stream_metadata_repository::{
    load_input_live_bitrate_bps, persist_input_live_bitrate_bps, LiveBitratePersistenceOutcome,
};
pub use m3u_playlist_iterator::*;
pub use m3u_repository::*;
pub use metadata_retry_record::*;
pub use network_access::*;
pub use playlist_backend::*;
pub use playlist_items::*;
pub use playlist_mem_cache::*;
pub use playlist_repository::*;
pub use playlist_source::*;
pub use playlist_stream::*;
pub use provider_account_info_repository::*;
pub use provider_dns_repository::*;
pub use qos_snapshot_repository::*;
pub use raw_group_catalog_repository::*;
pub use recording_repository::{
    PersistedRecordingTask, RecordingPartition, RecordingRepository, RecordingRepositorySnapshot,
};
pub use stalker_repository::*;
pub use startup_migration::*;
pub use storage::*;
pub use storage_const::*;
pub use stream_codec_repository::*;
pub use stream_history::*;
pub use strm_repository::*;
pub use target_bouquet_repository::*;
pub use target_id_mapping::*;
pub mod target_stream_item;
pub use target_stream_item::*;
// The B+Tree storage engine is its own package. Aliased under its historical
// module name so every `crate::bplustree::X` path keeps resolving.
pub use tuliprox_btree as bplustree;
pub use tuliprox_btree::*;
pub use user_db_repair::*;
pub use user_repository::*;
pub use vod_catchup::*;
pub use xtream_guide_movies::XtreamGuideMovies;
#[cfg(feature = "test-support")]
pub use xtream_guide_movies::{BEFORE_XMLTV_DOCUMENT_LOCK, XMLTV_ATTEMPT_COUNT, XMLTV_DOCUMENT_LOCK_PAUSE_ATTEMPTS};
pub use xtream_playlist_iterator::*;
pub use xtream_repository::*;

pub mod override_repository;
pub use override_repository::*;
pub mod override_status;
pub use override_status::*;
pub mod player_favourites_repository;
pub mod player_teams_repository;
pub mod sync_repository;
pub mod user_settings_repository;
pub mod watch_progress_repository;
