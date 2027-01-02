mod api_proxy;
mod main_config;
mod messaging_test;
mod permissions;
mod persisted_validation;
mod plans;
mod provider;
mod revision;
mod routes;
mod secrets;
mod sources_config;

#[cfg(test)]
mod tests;

pub(in crate::api::endpoints) use revision::file_revision_from_bytes;
pub use routes::{v1_api_config_register, v1_api_config_register_with_permissions};
