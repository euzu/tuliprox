mod setup_context;
mod setup_easy;
mod setup_helpers;
mod setup_step;
mod step_api_users;
mod step_config;
mod step_easy_player;
mod step_easy_source;
mod step_finish;
mod step_mode_switch;
mod step_plugins;
mod step_sources;
mod step_welcome;

pub use self::{
    setup_context::*, setup_helpers::validate_credentials, setup_step::*, step_mode_switch::ModeSwitchButton,
};
