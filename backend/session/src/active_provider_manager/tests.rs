use super::{ActiveProviderManager, ConnectionKind, PlaybackLeaseRef};

mod admission;
mod behavior;
mod capacity_probe;
mod config_update;
mod eof_release;
mod lifecycle;
mod retry;
mod shared_rebind;
mod support;
mod terminal;

use self::support::{
    acquire_live_hls_from_lineup, alias_pool, build_test_app_config, confirmed_alias_request,
    create_test_app_config_single_provider_pool, create_test_app_config_single_unlimited_provider_pool,
    create_test_app_config_with_dual_provider_pool, create_test_app_config_with_pool,
    live_hls_playback_on_alias_with_lapsed_lease,
};
