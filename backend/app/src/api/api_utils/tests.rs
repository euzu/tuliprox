use super::*;

mod admission;
mod catchup;
mod cleanup;
mod http_load;
mod http_smoke;
mod http_soak;
mod local_files;
mod maintenance;
mod media_server_stream;
mod network_access;
mod per_input_proxy;
mod player_access;
mod provider_leases;
mod provider_urls;
mod resource_proxy;
mod serialization;
mod session_identity;
mod signing;
mod stalker;
mod stream_responses;
mod support;

use self::support::{
    create_test_app_config, create_test_app_state_for_config, create_test_app_state_with_stream_config,
    create_test_dual_provider_app_config, create_test_dual_provider_app_state,
    create_test_dual_provider_app_state_with_type, create_test_live_channel, create_test_local_channel,
    create_test_provider_app_config, create_test_provider_app_state, create_test_shared_target, load_test_channel,
    load_test_rss_kib, load_test_session, load_test_user, mock_geoip, spawn_controlled_fake_origin,
    spawn_legacy_hls_test_origin, spawn_load_test_origin, spawn_range_aware_test_origin, user_with_network_access,
    validate_load_response, FakeOriginMode,
};
pub(crate) use self::support::{create_test_app_state, create_test_fingerprint};

mod admission_eviction_policy;
mod admission_request_classification;
mod admission_session_admission;
mod admission_strategy_chain;
mod playback_id_replacement;
mod web_player_sessions;

mod recording_shared_stream_rides;
mod stream_responses_free_shared_joins;
mod stream_responses_provider_capacity;
mod stream_responses_provider_fallback;
mod stream_responses_response_headers;
mod stream_responses_session_activation;

mod provider_acquire_characterization;

mod failover_group_hot_apply;
mod failover_group_playback;
mod failover_group_probe;
mod failover_group_runtime;
mod failover_group_selection;
mod failover_group_sticky;
pub(crate) mod group_playback_support;
