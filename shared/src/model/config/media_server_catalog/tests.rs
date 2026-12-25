use super::*;
use crate::{
    model::{
        ConfigInputAliasDto, ConfigInputDto, ConfigInputOptionsDto, ConfigProviderDto, DnsPrefer, DnsScheme, InputType,
        OnConnectErrorPolicy, OnResolveErrorPolicy, Prepare, ProviderDnsDto, ProviderUrlSelectionPolicy,
    },
    utils::Internable,
};
use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
};

fn prepare_dto(dto: &mut ConfigInputDto) -> Result<u16, TuliproxError> { dto.prepare(0, false, &HashSet::new(), None) }

fn media_server_config_with_library() -> MediaServerInputConfigDto {
    MediaServerInputConfigDto {
        libraries: vec![MediaServerLibrarySelector::Name("Movies".to_string())],
        ..MediaServerInputConfigDto::default()
    }
}

#[test]
fn collection_groups_are_read_for_every_media_server() {
    for input_type in [InputType::Plex, InputType::Emby, InputType::Jellyfin, InputType::Silo] {
        let mut media_server =
            MediaServerInputConfigDto { token: Some("token".to_string()), ..media_server_config_with_library() };
        media_server.collection_groups = serde_json::from_str(
            r#"[{"pattern":"^(?<service>.+) Movies$","group":" ${service} "},{"pattern":"Picks","group":" "}]"#,
        )
        .expect("rules parse");
        let mut dto = ConfigInputDto {
            name: "home".intern(),
            input_type,
            url: "http://192.0.2.1:8096".to_string(),
            media_server: Some(media_server),
            ..ConfigInputDto::default()
        };

        prepare_dto(&mut dto).expect("rules are valid");

        let rules = dto.media_server.expect("media server").collection_groups;
        assert_eq!(rules[0].group_for("Netflix Movies").as_deref(), Some("Netflix"));
        assert_eq!(rules[0].group_for("Netflix"), None);
        assert_eq!(rules[1].group, None);
        assert_eq!(rules[1].group_for(" Staff Picks ").as_deref(), Some("Staff Picks"));
    }
}

#[test]
fn collection_groups_refuse_empty_and_broken_patterns() {
    for pattern in [" ", "(Netflix"] {
        let mut media_server = media_server_config_with_library();
        media_server.collection_groups =
            vec![MediaServerCollectionGroupDto { pattern: pattern.to_string(), group: None }];

        let error = media_server.prepare(&"home".intern()).expect_err("pattern is refused").to_string();

        assert!(error.contains("collection_groups") && error.contains("home"), "{error}");
    }
}

#[test]
fn collection_groups_name_only_captures_of_their_pattern() {
    let unknown = |pattern: &str, group: &str| {
        MediaServerCollectionGroupDto { pattern: pattern.to_string(), group: Some(group.to_string()) }
            .unknown_capture()
            .map(str::to_string)
    };

    assert_eq!(unknown("^Netflix (.+)$", "$0 $1 ${1}"), None);
    assert_eq!(unknown("^(?<service>.+) Movies$", "${service}: $service"), None);
    assert_eq!(unknown("^Netflix (.+)$", "Netflix $2"), Some("2".to_string()));
    assert_eq!(unknown("^Netflix (.+)$", "$1_new"), Some("1_new".to_string()));
    assert_eq!(unknown("^Netflix (.+)$", "${title}"), Some("title".to_string()));
    assert_eq!(unknown("^Netflix (.+)$", "5 $ and $$9"), None);
    assert_eq!(unknown("^Netflix (.+)$", "${open $2"), Some("2".to_string()));

    let mut media_server = media_server_config_with_library();
    media_server.collection_groups =
        vec![MediaServerCollectionGroupDto { pattern: "^Netflix".to_string(), group: Some("$1".to_string()) }];
    let error = media_server.prepare(&"home".intern()).expect_err("unknown capture is refused").to_string();
    assert!(error.contains("no capture '1'"), "{error}");
}

mod catalog_auth;
mod input_provider_compatibility;
