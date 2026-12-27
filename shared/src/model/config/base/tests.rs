use super::*;
use crate::{
    defaults::{
        CONFIG_PATH, DEFAULT_BACKUP_DIR, DEFAULT_STORAGE_DIR, DEFAULT_USER_CONFIG_DIR, MAPPING_FILE, TEMPLATE_FILE,
    },
    model::RecordingConfigDto,
};
use serde_json::json;

#[test]
fn prepare_normalizes_uppercase_vod_default_extensions() {
    let mut cfg = ConfigDto {
        library: Some(crate::model::LibraryConfigDto {
            supported_vod_extensions: ["MP4", "MKV", "AVI", "MOV", "TS", "M4V", "WEBM"].map(str::to_string).to_vec(),
            ..crate::model::LibraryConfigDto::default()
        }),
        ..ConfigDto::default()
    };
    cfg.prepare(false).expect("prepare should succeed");
    let library = cfg.library.expect("library present");
    assert_eq!(library.supported_vod_extensions, crate::defaults::default_supported_vod_extensions());
    assert_eq!(library.supported_audio_extensions, crate::defaults::default_supported_audio_extensions());
}

#[test]
fn prepare_dot_only_extensions_become_defaults() {
    let mut cfg = ConfigDto {
        library: Some(crate::model::LibraryConfigDto {
            supported_vod_extensions: vec![".".to_string()],
            supported_audio_extensions: vec![".".to_string()],
            ..crate::model::LibraryConfigDto::default()
        }),
        ..ConfigDto::default()
    };
    cfg.prepare(false).expect("prepare should succeed");
    let library = cfg.library.expect("library present");
    assert_eq!(library.supported_vod_extensions, crate::defaults::default_supported_vod_extensions());
    assert_eq!(library.supported_audio_extensions, crate::defaults::default_supported_audio_extensions());
}

#[test]
fn prepare_removes_audio_extensions_from_the_vod_list() {
    let mut cfg = ConfigDto {
        library: Some(crate::model::LibraryConfigDto {
            supported_vod_extensions: vec![" .MP3 ".to_string(), "MKV".to_string()],
            supported_audio_extensions: vec![" FLAC ".to_string()],
            ..crate::model::LibraryConfigDto::default()
        }),
        ..ConfigDto::default()
    };
    cfg.prepare(false).expect("prepare should succeed");
    let library = cfg.library.expect("library present");
    assert_eq!(library.supported_vod_extensions, vec!["mkv".to_string()]);
    assert_eq!(library.supported_audio_extensions, vec!["flac".to_string()]);
}

#[test]
fn prepare_rejects_an_extension_in_both_library_lists() {
    let mut cfg = ConfigDto {
        library: Some(crate::model::LibraryConfigDto {
            supported_vod_extensions: vec!["xyz".to_string()],
            supported_audio_extensions: vec!["xyz".to_string()],
            ..crate::model::LibraryConfigDto::default()
        }),
        ..ConfigDto::default()
    };
    let err = cfg.prepare(false).expect_err("overlap must fail");
    assert!(err.to_string().contains("'xyz'"), "{err}");
}

#[test]
fn default_uses_connect_timeout_default_value() {
    let cfg = ConfigDto::default();
    assert_eq!(cfg.connect_timeout_secs, default_connect_timeout_secs());
    assert_eq!(cfg.interner_gc.interval_secs, default_interner_gc_interval_secs());
    assert_eq!(cfg.interner_gc.min_pool_size, default_interner_gc_min_pool_size());
}

#[test]
fn custom_video_stream_defaults_are_true_and_502() {
    let cfg = ConfigDto::default();
    assert!(cfg.custom_stream_response.enabled);
    assert_eq!(cfg.custom_stream_response.error_status, 502);
}

#[test]
fn prepare_rejects_non_4xx_5xx_custom_stream_response_error_status() {
    for bad in [200u16, 100, 399, 600, 1000] {
        let mut cfg = ConfigDto {
            custom_stream_response: crate::model::CustomStreamResponseConfigDto {
                error_status: bad,
                ..crate::model::CustomStreamResponseConfigDto::default()
            },
            ..ConfigDto::default()
        };
        let err = cfg.prepare(false).expect_err(&format!("status {bad} must be rejected"));
        let msg = format!("{err}");
        assert!(msg.contains("custom_stream_response_error_status"), "status {bad} msg: {msg}");
    }
}

#[test]
fn prepare_accepts_4xx_and_5xx_custom_stream_response_error_status() {
    for ok in [400u16, 404, 500, 502, 503, 599] {
        let mut cfg = ConfigDto {
            custom_stream_response: crate::model::CustomStreamResponseConfigDto {
                error_status: ok,
                ..crate::model::CustomStreamResponseConfigDto::default()
            },
            ..ConfigDto::default()
        };
        assert!(cfg.prepare(false).is_ok(), "status {ok} must be accepted");
    }
}

#[test]
fn prepare_clamps_zero_custom_stream_response_error_status_to_default() {
    let mut cfg = ConfigDto {
        custom_stream_response: crate::model::CustomStreamResponseConfigDto {
            error_status: 0,
            ..crate::model::CustomStreamResponseConfigDto::default()
        },
        ..ConfigDto::default()
    };
    cfg.prepare(false).expect("zero must be silently clamped, not rejected");
    assert_eq!(cfg.custom_stream_response.error_status, 502);
}

#[test]
fn serializing_skips_default_storage_backup_and_user_config_dirs() {
    let cfg = ConfigDto {
        storage_dir: Some(DEFAULT_STORAGE_DIR.to_string()),
        backup_dir: Some(DEFAULT_BACKUP_DIR.to_string()),
        user_config_dir: Some(DEFAULT_USER_CONFIG_DIR.to_string()),
        ..ConfigDto::default()
    };

    let serialized = serde_json::to_string(&cfg).expect("config serialization should succeed");
    assert!(
        !serialized.contains("\"storage_dir\""),
        "expected no storage_dir field for default value, got: {serialized}"
    );
    assert!(
        !serialized.contains("\"backup_dir\""),
        "expected no backup_dir field for default value, got: {serialized}"
    );
    assert!(
        !serialized.contains("\"user_config_dir\""),
        "expected no user_config_dir field for default value, got: {serialized}"
    );
}

#[test]
fn serializing_keeps_non_default_storage_and_backup_dirs() {
    let cfg = ConfigDto {
        storage_dir: Some("custom-storage".to_string()),
        backup_dir: Some("custom-backup".to_string()),
        user_config_dir: Some("custom-user-config".to_string()),
        ..ConfigDto::default()
    };

    let serialized = serde_json::to_string(&cfg).expect("config serialization should succeed");
    assert!(
        serialized.contains("\"storage_dir\""),
        "expected storage_dir field for non-default value, got: {serialized}"
    );
    assert!(
        serialized.contains("\"backup_dir\""),
        "expected backup_dir field for non-default value, got: {serialized}"
    );
    assert!(
        serialized.contains("\"user_config_dir\""),
        "expected user_config_dir field for non-default value, got: {serialized}"
    );
}

#[test]
fn main_config_from_applies_default_storage_backup_and_user_config_dirs() {
    let mut cfg = ConfigDto::default();
    cfg.prepare(false).expect("prepare should succeed");
    let main = MainConfigDto::from(&cfg);
    assert_eq!(main.storage_dir.as_deref(), Some(DEFAULT_STORAGE_DIR));
    assert_eq!(main.backup_dir.as_deref(), Some(DEFAULT_BACKUP_DIR));
    assert_eq!(main.user_config_dir.as_deref(), Some(DEFAULT_USER_CONFIG_DIR));
    assert_eq!(main.mapping_path.as_deref(), Some(format!("./{CONFIG_PATH}/{MAPPING_FILE}").as_str()));
    assert_eq!(main.template_path.as_deref(), Some(format!("./{CONFIG_PATH}/{TEMPLATE_FILE}").as_str()));
}

#[test]
fn update_from_main_config_omits_default_optional_paths() {
    let mut cfg = ConfigDto::default();
    let main = MainConfigDto {
        storage_dir: Some(DEFAULT_STORAGE_DIR.to_string()),
        backup_dir: Some(DEFAULT_BACKUP_DIR.to_string()),
        user_config_dir: Some(DEFAULT_USER_CONFIG_DIR.to_string()),
        mapping_path: Some(format!("./{CONFIG_PATH}/{MAPPING_FILE}")),
        template_path: Some(format!("./{CONFIG_PATH}/{TEMPLATE_FILE}")),
        ..MainConfigDto::default()
    };

    cfg.update_from_main_config(&main);
    assert!(cfg.storage_dir.is_none());
    assert!(cfg.backup_dir.is_none());
    assert!(cfg.user_config_dir.is_none());
    assert!(cfg.mapping_path.is_none());
    assert!(cfg.template_path.is_none());
}

#[test]
fn prepare_sets_default_optional_paths() {
    let mut cfg = ConfigDto {
        storage_dir: None,
        backup_dir: None,
        user_config_dir: None,
        mapping_path: None,
        template_path: None,
        ..ConfigDto::default()
    };
    cfg.prepare(false).expect("prepare should succeed");
    assert_eq!(cfg.storage_dir.as_deref(), Some(DEFAULT_STORAGE_DIR));
    assert_eq!(cfg.backup_dir.as_deref(), Some(DEFAULT_BACKUP_DIR));
    assert_eq!(cfg.user_config_dir.as_deref(), Some(DEFAULT_USER_CONFIG_DIR));
    assert_eq!(cfg.mapping_path.as_deref(), Some(format!("./{CONFIG_PATH}/{MAPPING_FILE}").as_str()));
    assert_eq!(cfg.template_path.as_deref(), Some(format!("./{CONFIG_PATH}/{TEMPLATE_FILE}").as_str()));
}

#[test]
fn failover_path_is_optional_and_keeps_auto_detection_after_prepare() {
    let raw = r"
api:
  host: 127.0.0.1
  port: 8901
  web_root: ./web
storage_dir: .
failover_path: failover.d/
";
    let mut cfg: ConfigDto = serde_saphyr::from_str(raw).expect("config should deserialize");
    assert_eq!(cfg.failover_path.as_deref(), Some("failover.d/"));

    cfg.failover_path = None;
    cfg.prepare(false).expect("prepare should succeed");
    // no default is injected: an unset path lets the resolver auto-detect failover.yml / failover.d
    assert!(cfg.failover_path.is_none());
}

#[test]
fn update_from_main_config_keeps_failover_path_none_when_blank() {
    let mut cfg = ConfigDto { failover_path: Some("failover.d/".to_string()), ..ConfigDto::default() };
    for blank in [None, Some(String::new()), Some("   ".to_string())] {
        let main = MainConfigDto { failover_path: blank, ..MainConfigDto::default() };
        cfg.update_from_main_config(&main);
        assert!(cfg.failover_path.is_none());
    }
}

#[test]
fn update_from_main_config_round_trips_failover_path() {
    let mut cfg = ConfigDto::default();
    let main = MainConfigDto { failover_path: Some("failover.d/".to_string()), ..MainConfigDto::default() };
    cfg.update_from_main_config(&main);
    assert_eq!(cfg.failover_path.as_deref(), Some("failover.d/"));
    assert_eq!(MainConfigDto::from(&cfg).failover_path.as_deref(), Some("failover.d/"));
}

#[test]
fn explicit_default_failover_path_survives_serialization() {
    let cfg = ConfigDto { failover_path: Some("failover.yml".to_string()), ..ConfigDto::default() };
    let value = serde_json::to_value(&cfg).expect("config should serialize");
    let restored: ConfigDto = serde_json::from_value(value).expect("config should deserialize");
    assert_eq!(restored.failover_path.as_deref(), Some("failover.yml"));
}

#[test]
fn deserializing_rejects_legacy_video_ffprobe_fields() {
    let raw = json!({
        "api": {
            "host": "127.0.0.1",
            "port": 8901,
            "web_root": "./web"
        },
        "storage_dir": ".",
        "video": {
            "extensions": ["mp4"],
            "ffprobe_enabled": true
        }
    });

    let result: Result<ConfigDto, _> = serde_json::from_value(raw);
    assert!(result.is_err(), "legacy ffprobe field under video must fail");
    let err = result.unwrap_err().to_string();
    assert!(err.contains("ffprobe_enabled"), "unexpected error text: {err}");
}

#[test]
fn deserializing_rejects_legacy_data_dir_alias() {
    let raw = json!({
        "api": {
            "host": "127.0.0.1",
            "port": 8901,
            "web_root": "./web"
        },
        "data_dir": "."
    });

    let result: Result<ConfigDto, _> = serde_json::from_value(raw);
    assert!(result.is_err(), "data_dir should not deserialize");
}

#[test]
fn deserializing_accepts_legacy_working_dir_alias() {
    let raw = json!({
        "api": {
            "host": "127.0.0.1",
            "port": 8901,
            "web_root": "./web"
        },
        "working_dir": "."
    });

    let cfg: ConfigDto = serde_json::from_value(raw).expect("working_dir should deserialize as legacy alias");
    assert_eq!(cfg.storage_dir.as_deref(), Some("."));
}

#[test]
fn deserializing_accepts_missing_storage_dir() {
    let raw = json!({
        "api": {
            "host": "127.0.0.1",
            "port": 8901,
            "web_root": "./web"
        }
    });

    let cfg: ConfigDto = serde_json::from_value(raw).expect("missing storage_dir should deserialize");
    assert!(cfg.storage_dir.is_none());
}

#[test]
fn stream_history_defaults_to_disabled_and_safe() {
    let cfg = ConfigDto::default();

    assert!(cfg.reverse_proxy.is_none());
}

#[test]
fn stream_history_deserializes_under_reverse_proxy() {
    let raw = r"
api:
  host: 127.0.0.1
  port: 8901
  web_root: ./web
reverse_proxy:
  rewrite_secret: 00112233445566778899aabbccddeeff
  stream_history:
    stream_history_enabled: true
    stream_history_batch_size: 64
    stream_history_retention_days: 14
    stream_history_directory: /var/lib/tuliprox/history
";

    let cfg: ConfigDto = serde_saphyr::from_str(raw).expect("config should deserialize");
    let reverse_proxy = cfg.reverse_proxy.expect("reverse_proxy should deserialize");
    let stream_history = reverse_proxy.stream_history.expect("stream_history should deserialize");

    assert!(stream_history.stream_history_enabled);
    assert_eq!(stream_history.stream_history_batch_size, 64);
    assert_eq!(stream_history.stream_history_retention_days, 14);
    assert_eq!(stream_history.stream_history_directory, "/var/lib/tuliprox/history");
}

#[test]
fn stream_history_missing_values_keep_disabled_without_reverse_proxy() {
    let raw = r"
api:
  host: 127.0.0.1
  port: 8901
  web_root: ./web
";

    let cfg: ConfigDto = serde_saphyr::from_str(raw).expect("config should deserialize");

    assert!(cfg.reverse_proxy.is_none());
}

#[test]
fn stream_history_defaults_to_none_when_reverse_proxy_present_but_stream_history_omitted() {
    let raw = r#"
api:
  host: 127.0.0.1
  port: 8901
  web_root: ./web
reverse_proxy:
  resource_rewrite_disabled: false
  rewrite_secret: "00112233445566778899aabbccddeeff"
"#;

    let cfg: ConfigDto = serde_saphyr::from_str(raw).expect("config should deserialize");

    assert!(cfg.reverse_proxy.is_some());
    assert!(cfg.reverse_proxy.as_ref().and_then(|rp| rp.stream_history.as_ref()).is_none());
}

#[test]
fn is_stream_history_and_qos_enabled_match_nested_config() {
    let mut cfg = ConfigDto::default();
    assert!(!cfg.is_stream_history_enabled());
    assert!(!cfg.is_qos_aggregation_enabled());

    let rp = ReverseProxyConfigDto {
        stream_history: Some(crate::model::StreamHistoryConfigDto {
            stream_history_enabled: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    cfg.reverse_proxy = Some(rp);
    assert!(cfg.is_stream_history_enabled());
    assert!(!cfg.is_qos_aggregation_enabled());

    cfg.reverse_proxy.as_mut().unwrap().qos_aggregation =
        Some(crate::model::QosAggregationConfigDto { enabled: true, ..Default::default() });
    assert!(cfg.is_stream_history_enabled());
    assert!(cfg.is_qos_aggregation_enabled());

    // Disabling stream history disables QoS aggregation as well
    cfg.reverse_proxy.as_mut().unwrap().stream_history.as_mut().unwrap().stream_history_enabled = false;
    assert!(!cfg.is_stream_history_enabled());
    assert!(!cfg.is_qos_aggregation_enabled());
}

#[test]
fn is_recording_enabled_matches_nested_config() {
    let mut cfg = ConfigDto::default();
    assert!(!cfg.is_recording_enabled());

    let video = VideoConfigDto {
        recording: Some(RecordingConfigDto { enabled: true, ..Default::default() }),
        ..Default::default()
    };
    cfg.video = Some(video);
    assert!(cfg.is_recording_enabled());

    cfg.video.as_mut().unwrap().recording.as_mut().unwrap().enabled = false;
    assert!(!cfg.is_recording_enabled());
}

#[test]
fn absent_mcp_block_stays_absent_through_round_trip() {
    let raw = json!({ "api": { "host": "127.0.0.1", "port": 8901, "web_root": "./web" } });
    let cfg: ConfigDto = serde_json::from_value(raw).expect("config without mcp should deserialize");
    assert!(cfg.mcp.is_none());

    let serialized = serde_json::to_value(&cfg).expect("config should serialize");
    assert!(serialized.get("mcp").is_none());
}

#[test]
fn mcp_block_deserializes_with_defaults_and_overrides() {
    let raw = json!({
        "api": { "host": "127.0.0.1", "port": 8901, "web_root": "./web" },
        "mcp": { "enabled": true, "allowed_origins": ["https://claude.ai"] }
    });
    let cfg: ConfigDto = serde_json::from_value(raw).expect("config with mcp should deserialize");
    let mcp = cfg.mcp.expect("mcp block");
    assert!(mcp.enabled);
    assert!(mcp.read_only);
    assert_eq!(mcp.allowed_origins, vec!["https://claude.ai".to_string()]);
    assert_eq!(mcp.max_response_bytes, 262_144);
}

#[test]
fn prepare_rejects_too_small_mcp_response_limit() {
    let mut cfg =
        ConfigDto { mcp: Some(McpConfigDto { max_response_bytes: 1, ..Default::default() }), ..Default::default() };
    assert!(cfg.prepare(false).is_err());
}

#[test]
fn prepare_rejects_invalid_named_proxies() {
    let dto = |name: &str, url: Option<&str>, direct: bool| crate::model::NamedProxyConfigDto {
        name: name.to_string(),
        url: url.map(ToString::to_string),
        direct,
        ..Default::default()
    };

    let mut reserved =
        ConfigDto { proxies: Some(vec![dto("Default", Some("http://127.0.0.1:8001"), false)]), ..Default::default() };
    let err = reserved.prepare(false).expect_err("reserved proxy name must fail");
    assert!(err.to_string().contains("reserved"), "{err}");

    let mut empty =
        ConfigDto { proxies: Some(vec![dto("   ", Some("http://127.0.0.1:8001"), false)]), ..Default::default() };
    assert!(empty.prepare(false).is_err());

    let mut missing_url = ConfigDto { proxies: Some(vec![dto("proxy_a", None, false)]), ..Default::default() };
    let err = missing_url.prepare(false).expect_err("a proxied entry needs a url");
    assert!(err.to_string().contains("requires a url"), "{err}");

    let mut url_on_direct =
        ConfigDto { proxies: Some(vec![dto("direct_a", Some("http://127.0.0.1:8001"), true)]), ..Default::default() };
    let err = url_on_direct.prepare(false).expect_err("a direct entry must not set a url");
    assert!(err.to_string().contains("must not set a url"), "{err}");

    let mut direct = ConfigDto { proxies: Some(vec![dto("direct_a", None, true)]), ..Default::default() };
    direct.prepare(false).expect("a direct entry without a url is valid");

    let mut duplicate = ConfigDto {
        proxies: Some(vec![
            dto("dup", Some("http://127.0.0.1:8001"), false),
            dto("dup", Some("http://127.0.0.1:8002"), false),
        ]),
        ..Default::default()
    };
    let err = duplicate.prepare(false).expect_err("duplicate proxy names must fail");
    assert!(err.to_string().contains("Duplicate proxy name 'dup'"), "{err}");
}

#[test]
fn named_proxies_skip_serializing_when_absent() {
    let cfg = ConfigDto::default();
    let val = serde_json::to_value(&cfg).expect("serialize ConfigDto");
    assert!(val.get("proxies").is_none());

    let direct = crate::model::NamedProxyConfigDto { name: "direct_a".to_string(), direct: true, ..Default::default() };
    let val = serde_json::to_value(&direct).expect("serialize NamedProxyConfigDto");
    assert!(val.get("url").is_none());
    assert!(val.get("inputs").is_none());
    assert!(val.get("aliases").is_none());
    assert!(val.get("providers").is_none());
}

#[test]
fn subsonic_block_is_absent_by_default_and_round_trips_when_set() {
    let cfg = ConfigDto::default();
    assert_eq!(cfg.subsonic, None);
    let val = serde_json::to_value(&cfg).expect("serialize ConfigDto");
    assert!(val.get("subsonic").is_none());

    let enabled = ConfigDto {
        subsonic: Some(crate::model::SubsonicConfigDto {
            enabled: true,
            legacy_plaintext_auth: true,
            ..crate::model::SubsonicConfigDto::default()
        }),
        ..ConfigDto::default()
    };
    let json = serde_json::to_string(&enabled).expect("serialize enabled config");
    let parsed: ConfigDto = serde_json::from_str(&json).expect("deserialize enabled config");
    assert_eq!(
        parsed.subsonic,
        Some(crate::model::SubsonicConfigDto {
            enabled: true,
            legacy_plaintext_auth: true,
            ..crate::model::SubsonicConfigDto::default()
        })
    );
}

#[test]
fn subsonic_block_parses_from_yaml_shape() {
    let yaml = "api:\n  host: 127.0.0.1\n  port: 8080\n  web_root: ./web\nsubsonic:\n  enabled: true\n";
    let parsed: ConfigDto = serde_saphyr::from_str(yaml).expect("parse yaml config");
    assert_eq!(
        parsed.subsonic,
        Some(crate::model::SubsonicConfigDto { enabled: true, ..crate::model::SubsonicConfigDto::default() })
    );
}

#[test]
fn web_player_block_is_absent_by_default_and_round_trips_when_set() {
    let cfg = ConfigDto::default();
    assert_eq!(cfg.web_player, None);
    let val = serde_json::to_value(&cfg).expect("serialize ConfigDto");
    assert!(val.get("web_player").is_none());

    let custom = ConfigDto {
        web_player: Some(crate::model::WebPlayerConfigDto {
            max_streams: 20,
            max_conversions: 0,
            progress_filter: None,
        }),
        ..ConfigDto::default()
    };
    let json = serde_json::to_string(&custom).expect("serialize web_player config");
    let parsed: ConfigDto = serde_json::from_str(&json).expect("deserialize web_player config");
    assert_eq!(
        parsed.web_player,
        Some(crate::model::WebPlayerConfigDto { max_streams: 20, max_conversions: 0, progress_filter: None })
    );
}

#[test]
fn web_player_block_prepare_clears_empty_and_refuses_zero_max_streams() {
    let mut cfg = ConfigDto { web_player: Some(crate::model::WebPlayerConfigDto::default()), ..ConfigDto::default() };
    cfg.api.host = "127.0.0.1".to_string();
    cfg.prepare(false).expect("default web_player prepares cleanly");
    assert_eq!(cfg.web_player, None, "empty web_player section disappears on prepare");

    let mut invalid = ConfigDto {
        web_player: Some(crate::model::WebPlayerConfigDto {
            max_streams: 0,
            max_conversions: 2,
            progress_filter: None,
        }),
        ..ConfigDto::default()
    };
    invalid.api.host = "127.0.0.1".to_string();
    let err = invalid.prepare(false).expect_err("max_streams 0 must be refused");
    assert!(err.to_string().contains("web_player.max_streams"), "{err}");
}

#[test]
fn web_player_block_parses_from_yaml_shape() {
    let yaml = "api:\n  host: 127.0.0.1\n  port: 8080\n  web_root: ./web\nweb_player:\n  max_streams: 16\n  max_conversions: 0\n";
    let parsed: ConfigDto = serde_saphyr::from_str(yaml).expect("parse yaml config");
    assert_eq!(
        parsed.web_player,
        Some(crate::model::WebPlayerConfigDto { max_streams: 16, max_conversions: 0, progress_filter: None })
    );
}

const API_YAML: &str = "api:\n  host: 127.0.0.1\n  port: 8901\n  web_root: ./web\n";

#[test]
fn flat_keys_read_into_the_blocks() {
    let raw = format!(
        "{API_YAML}custom_stream_response_enabled: false\ncustom_stream_response_path: /srv/res\n\
         custom_stream_response_timeout_secs: 7\ncustom_stream_response_error_status: 404\n\
         interner_gc_interval_secs: 30\ninterner_gc_min_pool_size: 9\n"
    );
    let cfg: ConfigDto = serde_saphyr::from_str(&raw).expect("flat config");
    assert_eq!(
        cfg.custom_stream_response,
        crate::model::CustomStreamResponseConfigDto {
            enabled: false,
            path: Some("/srv/res".to_string()),
            timeout_secs: 7,
            error_status: 404,
        }
    );
    assert_eq!(cfg.interner_gc, crate::model::InternerGcConfigDto { interval_secs: 30, min_pool_size: 9 });
}

#[test]
fn blocks_read_into_the_blocks() {
    let raw = format!(
        "{API_YAML}custom_stream_response:\n  enabled: false\n  path: /srv/res\n  timeout_secs: 7\n  error_status: 404\n\
         interner_gc:\n  interval_secs: 30\n  min_pool_size: 9\n"
    );
    let cfg: ConfigDto = serde_saphyr::from_str(&raw).expect("block config");
    assert_eq!(
        cfg.custom_stream_response,
        crate::model::CustomStreamResponseConfigDto {
            enabled: false,
            path: Some("/srv/res".to_string()),
            timeout_secs: 7,
            error_status: 404,
        }
    );
    assert_eq!(cfg.interner_gc, crate::model::InternerGcConfigDto { interval_secs: 30, min_pool_size: 9 });
}

#[test]
fn block_values_win_over_flat_keys_and_flat_keys_fill_the_gaps() {
    let raw = format!(
        "{API_YAML}custom_stream_response_enabled: false\ncustom_stream_response_timeout_secs: 7\n\
         custom_stream_response_path: /flat\ncustom_stream_response:\n  enabled: true\n  timeout_secs: 0\n  path: null\n\
         interner_gc_interval_secs: 30\ninterner_gc_min_pool_size: 9\ninterner_gc:\n  interval_secs: 180\n"
    );
    let cfg: ConfigDto = serde_saphyr::from_str(&raw).expect("mixed config");
    assert!(cfg.custom_stream_response.enabled, "block enabled wins over the flat key");
    assert_eq!(cfg.custom_stream_response.timeout_secs, 0, "block timeout wins over the flat key");
    assert_eq!(cfg.custom_stream_response.path, None, "block path null wins over the flat key");
    assert_eq!(cfg.custom_stream_response.error_status, 502, "no key keeps the default");
    assert_eq!(cfg.interner_gc.interval_secs, 180, "block interval wins over the flat key");
    assert_eq!(cfg.interner_gc.min_pool_size, 9, "flat key fills the missing block field");
}

#[test]
fn only_some_flat_keys_keep_the_other_defaults() {
    let raw = format!("{API_YAML}custom_stream_response_enabled: false\ninterner_gc_min_pool_size: 5\n");
    let cfg: ConfigDto = serde_saphyr::from_str(&raw).expect("partial flat config");
    assert!(!cfg.custom_stream_response.enabled);
    assert_eq!(cfg.custom_stream_response.path.as_deref(), Some(crate::defaults::DEFAULT_CUSTOM_STREAM_RESPONSE_PATH));
    assert_eq!(cfg.custom_stream_response.timeout_secs, 0);
    assert_eq!(cfg.custom_stream_response.error_status, 502);
    assert_eq!(cfg.interner_gc.interval_secs, 180);
    assert_eq!(cfg.interner_gc.min_pool_size, 5);
}

#[test]
fn flat_path_null_reads_as_none() {
    let raw = format!("{API_YAML}custom_stream_response_path: null\n");
    let cfg: ConfigDto = serde_saphyr::from_str(&raw).expect("null path config");
    assert_eq!(cfg.custom_stream_response.path, None);
    let raw = format!("{API_YAML}custom_stream_response:\n  path: /block\ncustom_stream_response_path: null\n");
    let cfg: ConfigDto = serde_saphyr::from_str(&raw).expect("block path wins");
    assert_eq!(cfg.custom_stream_response.path.as_deref(), Some("/block"));
    // The config API sends JSON: an explicit null there is a block value too.
    let json = json!({
        "api": { "host": "127.0.0.1", "port": 8901, "web_root": "./web" },
        "custom_stream_response": { "path": null },
        "custom_stream_response_path": "/flat"
    });
    let cfg: ConfigDto = serde_json::from_value(json).expect("json block path null wins");
    assert_eq!(cfg.custom_stream_response.path, None);
    let json = json!({
        "api": { "host": "127.0.0.1", "port": 8901, "web_root": "./web" },
        "custom_stream_response_path": null
    });
    let cfg: ConfigDto = serde_json::from_value(json).expect("json flat path null");
    assert_eq!(cfg.custom_stream_response.path, None);
}

#[test]
fn default_blocks_are_not_written() {
    let cfg = ConfigDto::default();
    let serialized = serde_json::to_string(&cfg).expect("serialize default");
    assert!(!serialized.contains("custom_stream_response\""), "default block omitted: {serialized}");
    assert!(!serialized.contains("interner_gc\""), "default interner block omitted: {serialized}");
    let yaml = serde_saphyr::to_string(&cfg).expect("serialize default yaml");
    assert!(!yaml.contains("custom_stream_response"), "default block omitted: {yaml}");
    assert!(!yaml.contains("interner_gc"), "default interner block omitted: {yaml}");
    // A deserialized empty config serializes without the blocks as well.
    let parsed: ConfigDto = serde_saphyr::from_str(API_YAML).expect("empty config");
    let serialized = serde_saphyr::to_string(&parsed).expect("serialize parsed");
    assert!(!serialized.contains("custom_stream_response"), "parsed defaults omitted: {serialized}");
    assert!(!serialized.contains("interner_gc"), "parsed defaults omitted: {serialized}");
}

#[test]
fn unknown_keys_are_refused_at_the_top_level_and_in_a_block() {
    let raw = format!("{API_YAML}no_such_key: 1\n");
    let err = serde_saphyr::from_str::<ConfigDto>(&raw).expect_err("unknown top level key");
    assert!(err.to_string().contains("no_such_key"), "{err}");
    let raw = format!("{API_YAML}custom_stream_response:\n  no_such_key: 1\n");
    let err = serde_saphyr::from_str::<ConfigDto>(&raw).expect_err("unknown block key");
    assert!(err.to_string().contains("no_such_key"), "{err}");
    let raw = format!("{API_YAML}interner_gc:\n  no_such_key: 1\n");
    let err = serde_saphyr::from_str::<ConfigDto>(&raw).expect_err("unknown interner key");
    assert!(err.to_string().contains("no_such_key"), "{err}");
}

#[test]
fn round_trip_never_writes_a_flat_key() {
    let raw = format!(
        "{API_YAML}custom_stream_response_enabled: false\ncustom_stream_response_path: /srv/res\n\
         interner_gc_interval_secs: 30\n"
    );
    let cfg: ConfigDto = serde_saphyr::from_str(&raw).expect("flat config");
    let written = serde_saphyr::to_string(&cfg).expect("write config");
    for flat in [
        "custom_stream_response_enabled",
        "custom_stream_response_path",
        "custom_stream_response_timeout_secs",
        "custom_stream_response_error_status",
        "interner_gc_interval_secs",
        "interner_gc_min_pool_size",
    ] {
        assert!(!written.contains(flat), "flat key {flat} written: {written}");
    }
    assert!(written.contains("custom_stream_response:"), "{written}");
    assert!(written.contains("interner_gc:"), "{written}");
    let restored: ConfigDto = serde_saphyr::from_str(&written).expect("read back");
    assert_eq!(restored.custom_stream_response, cfg.custom_stream_response);
    assert_eq!(restored.interner_gc, cfg.interner_gc);
}
