mod action_card;
// Shared with the build script, which is the only caller outside of tests.
#[cfg(test)]
mod changelog_headlines;
mod credits_action_card;
mod dashboard_view;
mod discord_action_card;
mod documentation_action_card;
mod expiring_accounts_card;
mod github_action_card;
mod ipinfo_action_card;
mod log_console;
mod logs_view;
mod maintenance_action_card;
mod maintenance_dialog;
mod maintenance_state;
mod metrics_history;
mod playlist_progress_status_card;
mod plugin_metrics;
mod sparkline;
mod stats_view;
mod status_card;
mod user_action_card;
mod version_action_card;
mod whats_new_action_card;

mod provider_connections;
mod stream_display;
mod stream_history_view;
mod streams_view;

pub use self::{
    action_card::*, credits_action_card::*, dashboard_view::*, discord_action_card::*, documentation_action_card::*,
    expiring_accounts_card::*, github_action_card::*, ipinfo_action_card::*, log_console::*, logs_view::*,
    maintenance_action_card::*, metrics_history::*, playlist_progress_status_card::*, plugin_metrics::*,
    provider_connections::*, sparkline::*, stats_view::*, status_card::*, stream_display::*, stream_history_view::*,
    streams_view::*, user_action_card::*, version_action_card::*, whats_new_action_card::*,
};
