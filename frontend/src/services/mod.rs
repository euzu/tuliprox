mod auth_service;
mod config_files_service;
mod config_service;
mod dialog_service;
mod event_service;
mod expirations_service;
mod failover_service;
mod flags_service;
mod job_service;
mod maintenance_service;
mod metadata_queue_service;
mod music_service;
mod playlist_service;
mod plugin_service;
mod plugin_ui_service;
mod rbac_service;
mod recording_service;
mod requests;
mod setup_service;
mod status_service;
mod stream_history_service;
mod streams_service;
mod target_bouquet_service;
mod toastr_service;
mod tv_channels_service;
mod user_api_service;
mod user_service;
mod web_live_service;
mod web_player_service;
mod websocket_service;

pub use self::{
    auth_service::*, config_files_service::*, config_service::*, dialog_service::*, event_service::*,
    expirations_service::*, failover_service::*, flags_service::*, job_service::*, maintenance_service::*,
    metadata_queue_service::*, music_service::*, playlist_service::*, plugin_service::*, plugin_ui_service::*,
    rbac_service::*, recording_service::*, requests::*, setup_service::*, status_service::*, stream_history_service::*,
    streams_service::*, target_bouquet_service::*, toastr_service::*, tv_channels_service::*, user_api_service::*,
    user_service::*, web_live_service::*, web_player_service::*, websocket_service::*,
};

mod user_settings_service;
mod web_catalog_service;
mod web_favourites_service;
mod web_home_service;
mod web_progress_service;
mod web_sports_service;
pub use user_settings_service::*;
pub use web_catalog_service::*;
pub use web_favourites_service::*;
pub use web_home_service::*;
pub use web_progress_service::*;
pub use web_sports_service::*;
