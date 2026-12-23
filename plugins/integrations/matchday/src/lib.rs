//! Matchday: sports channel management for tuliprox.
//!
//! | Hook | Module | What it does |
//! | --- | --- | --- |
//! | `tasks.run` | [`task`] | `refresh-schedules`: caches the ESPN scoreboards and asks for a playlist update when a window opened |
//! | `rpc.call` | [`rpc`] | events, the match report, the planned channels, aliases and corrections |
//! | `playlist.loaded` | [`pipeline::loaded`] | merges each batch of a source into its inventory and matches its streams against the cached events |
//! | `playlist.managed-channels` | [`pipeline::reconcile`] | plans, numbers, renders and returns the event channels and their programmes |
//!
//! | Module | Content |
//! | --- | --- |
//! | [`model`] | event, team, status, venue, broadcast, league |
//! | [`leagues`] | the built-in ESPN league table (`data/leagues.json`) |
//! | [`providers::espn`] | ESPN client and payload parsing |
//! | [`cache`] | the KV cache of provider days and its TTLs |
//! | [`logos`] | logo URLs through the host image cache |
//! | [`state`] | inventory, match results, plans, the match cache and user data, with chunked KV values |
//! | [`pipeline`] | the hook bodies: loaded inventory, reconcile, update trigger |
//! | [`team`] | team guide channels and managed team channels |
//! | [`time`] | the configured timezone, local days and their UTC bounds |

pub mod cache;
pub mod filler;
pub mod leagues;
pub mod lifecycle;
pub mod logos;
pub mod matching;
pub mod model;
pub mod numbering;
pub mod pipeline;
pub mod providers;
pub mod rpc;
pub mod settings;
pub mod state;
pub mod stats;
pub mod task;
pub mod team;
pub mod templates;
pub mod time;

use tuliprox_plugin_sdk::prelude::*;

#[tuliprox_plugin(manifest = "manifest.yml")]
mod plugin {
    use super::*;

    /// Settings, from `config-schema.json`. The default `lifecycle` parses them at
    /// `init`, so a top-level type error disables the instance with the parse
    /// error. The complex sections are read leniently by [`crate::settings`].
    #[tuliprox_plugin_settings]
    pub struct Settings {
        /// ESPN league codes to track (`nfl`, `eng.1`).
        #[serde(default, deserialize_with = "crate::settings::lenient_strings")]
        pub leagues: Vec<String>,
        /// Days of schedules to keep after today.
        #[serde(default = "crate::settings::default_days_ahead", deserialize_with = "crate::settings::lenient_u32")]
        pub days_ahead: u32,
        /// One entry per team channel: league, team, mode and lifecycle.
        #[serde(default)]
        pub teams: serde_json::Value,
        /// Days of team schedules to keep after today.
        #[serde(
            default = "crate::settings::default_team_schedule_days_ahead",
            deserialize_with = "crate::settings::lenient_team_schedule_days_ahead"
        )]
        pub team_schedule_days_ahead: u32,
        /// The channel id of a team channel (`{team_name|pascal}.{league_id}`).
        #[serde(
            default = "crate::settings::default_channel_id_format",
            deserialize_with = "crate::settings::lenient_string"
        )]
        pub channel_id_format: String,
        /// Fetch every emitted logo through the host image cache and emit the
        /// locally served URL.
        #[serde(default)]
        pub cache_logos: serde_json::Value,
        /// IANA timezone name that decides which calendar day an event belongs to.
        #[serde(default = "crate::settings::default_timezone", deserialize_with = "crate::settings::lenient_string")]
        pub timezone: String,
        /// The ESPN site API below `.../apis/site/v2/sports`.
        #[serde(
            default = "crate::settings::default_espn_base_url",
            deserialize_with = "crate::settings::lenient_string"
        )]
        pub espn_base_url: String,
        /// The OpenLigaDB REST API base URL.
        #[serde(
            default = "crate::settings::default_openligadb_base_url",
            deserialize_with = "crate::settings::lenient_string"
        )]
        pub openligadb_base_url: String,
        /// The Jolpica-F1 Ergast-compatible API base URL.
        #[serde(
            default = "crate::settings::default_jolpica_base_url",
            deserialize_with = "crate::settings::lenient_string"
        )]
        pub jolpica_base_url: String,
        /// The TheSportsDB JSON API base URL (without the API key segment).
        #[serde(
            default = "crate::settings::default_thesportsdb_base_url",
            deserialize_with = "crate::settings::lenient_string"
        )]
        pub thesportsdb_base_url: String,
        /// The TheSportsDB API key (`123` free tier when blank).
        #[serde(
            default = "crate::settings::default_thesportsdb_api_key",
            deserialize_with = "crate::settings::lenient_secret_string"
        )]
        pub thesportsdb_api_key: String,
        /// The MLB Stats API base URL.
        #[serde(
            default = "crate::settings::default_mlbstats_base_url",
            deserialize_with = "crate::settings::lenient_string"
        )]
        pub mlbstats_base_url: String,
        /// The HockeyTech feed base URL.
        #[serde(
            default = "crate::settings::default_hockeytech_base_url",
            deserialize_with = "crate::settings::lenient_string"
        )]
        pub hockeytech_base_url: String,
        /// The NASCAR schedule feed base URL.
        #[serde(
            default = "crate::settings::default_nascar_base_url",
            deserialize_with = "crate::settings::lenient_string"
        )]
        pub nascar_base_url: String,
        /// The Squiggle API base URL.
        #[serde(
            default = "crate::settings::default_squiggle_base_url",
            deserialize_with = "crate::settings::lenient_string"
        )]
        pub squiggle_base_url: String,
        /// The Bell Media TSN widget API base URL.
        #[serde(
            default = "crate::settings::default_bellmedia_base_url",
            deserialize_with = "crate::settings::lenient_string"
        )]
        pub bellmedia_base_url: String,
        /// Inputs to scan for event streams, with group and name filters.
        #[serde(default)]
        pub sources: serde_json::Value,
        /// Lifecycle timing, consolidation, keywords, feed separation and ordering.
        #[serde(default)]
        pub lifecycle: serde_json::Value,
        /// Channel numbers: range, stability, lanes, pins and priority teams.
        #[serde(default)]
        pub numbering: serde_json::Value,
        /// The group pattern managed channels are filed under.
        #[serde(default)]
        pub channel_group: serde_json::Value,
        /// `best_only` or `failover`.
        #[serde(default)]
        pub fallback_streams: serde_json::Value,
        /// Template assignments, custom templates and render preferences.
        #[serde(default)]
        pub templates: serde_json::Value,
        /// Pregame, postgame and idle filler switches and durations.
        #[serde(default)]
        pub filler: serde_json::Value,
        /// Ask the host for a playlist update when a lifecycle window changes.
        #[serde(default)]
        pub auto_update: serde_json::Value,
    }

    pub struct Matchday;

    impl Tasks for Matchday {
        fn run(ctx: TaskContext) -> Result<String, String> { task::run(&ctx) }
    }

    impl Rpc for Matchday {
        fn call(method: &str, payload: &str) -> Result<String, String> { rpc::call(method, payload) }
    }

    impl SourceHooksV1_1 for Matchday {
        fn on_playlist_loaded_batch(
            input_name: &str,
            batch: LoadedBatch,
            channels: Vec<Channel>,
        ) -> Result<Vec<ChannelChange>, String> {
            let settings = Settings::current()?;
            pipeline::loaded::on_playlist_loaded_batch(&settings, input_name, batch, &channels)
        }
    }

    impl ManagedChannelHooksV1_1 for Matchday {
        fn reconcile(req: &ManagedChannelRequest) -> Result<ManagedChannelResult, String> {
            let settings = Settings::current()?;
            pipeline::reconcile::reconcile(&settings, req)
        }
    }
}

pub use plugin::Settings;

/// Helpers for the unit tests.
#[cfg(test)]
pub(crate) mod testing {
    use std::sync::Mutex;

    /// The settings slot of `#[tuliprox_plugin_settings]` is one static for the
    /// whole test binary, so the tests that read it through `Settings::current()`
    /// take this lock instead of racing each other.
    pub(crate) static SETTINGS_LOCK: Mutex<()> = Mutex::new(());
}
