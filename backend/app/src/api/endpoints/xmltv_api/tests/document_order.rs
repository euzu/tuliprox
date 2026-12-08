use super::{create_test_app_state, response_body_text, test_config_with_storage, test_target_with_xtream_and_m3u};
use crate::{
    api::endpoints::xmltv_api::xmltv_api_register,
    model::{ApiProxyConfig, ConfigInput, ConfigSource, Epg, SourcesConfig},
    repository::{persist_playlist, TargetPlaylistPersistOptions},
};
use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{Request, StatusCode},
    Router,
};
use serde::Deserialize;
use shared::model::{
    ApiProxyConfigDto, ApiProxyServerInfoDto, EpgChannel, EpgProgramme, InputType, PlaylistGroup, PlaylistItem,
    PlaylistItemHeader, ProxyUserCredentialsDto, TargetUserDto, XtreamCluster,
};
use std::{net::SocketAddr, path::Path, sync::Arc};
use tower::ServiceExt;

async fn published_guide(root: &Path) -> Router {
    let app = create_test_app_state(test_config_with_storage(root.to_str().unwrap()));
    let target = Arc::new(test_target_with_xtream_and_m3u());
    let input = Arc::new(ConfigInput {
        name: "antenna".into(),
        input_type: InputType::M3u,
        enabled: true,
        ..Default::default()
    });
    app.app_config.sources.store(Arc::new(SourcesConfig {
        sources: vec![ConfigSource { inputs: vec![input.name.clone()], targets: vec![target.clone()] }],
        inputs: vec![input.clone()],
        ..Default::default()
    }));
    let mut groups = Vec::new();
    let mut guide = Epg::default();
    // Playlist order is deliberately the opposite of storage-key order.
    for (number, name) in [(1, "Zulu"), (2, "Alpha")] {
        let mut header = PlaylistItemHeader {
            id: number.to_string().into(),
            name: name.into(),
            title: name.into(),
            group: name.into(),
            epg_channel_id: Some(name.into()),
            input_name: input.name.clone(),
            url: format!("http://example.invalid/{number}.ts").into(),
            ..Default::default()
        };
        header.freeze_input_stream_id();
        header.gen_uuid();
        groups.push(PlaylistGroup {
            id: number,
            title: name.into(),
            xtream_cluster: XtreamCluster::Live,
            channels: vec![PlaylistItem { header }],
        });
        let mut channel = EpgChannel::new(name.into());
        channel.programmes.push(EpgProgramme::new_all(
            3600,
            7200,
            name.into(),
            Some(format!("{name} news").into()),
            None,
            None,
        ));
        guide.children.push(Arc::new(channel));
    }
    persist_playlist(
        &app.app_config,
        &mut groups,
        Some(&guide),
        &target,
        Some(&app.playlists),
        TargetPlaylistPersistOptions::default(),
    )
    .await
    .unwrap();
    let proxy = ApiProxyConfig::from(&ApiProxyConfigDto {
        server: vec![ApiProxyServerInfoDto {
            name: "default".into(),
            protocol: "http".into(),
            host: "localhost".into(),
            timezone: "UTC".into(),
            ..Default::default()
        }],
        user: vec![TargetUserDto {
            target: target.name.clone(),
            credentials: [("all", None), ("limited", Some(r#"Group = "Alpha""#))]
                .map(|(name, filter)| ProxyUserCredentialsDto {
                    username: name.into(),
                    password: "pass".into(),
                    filter: filter.map(str::to_owned),
                    ..Default::default()
                })
                .into(),
        }],
        ..Default::default()
    });
    app.app_config.set_api_proxy(proxy).unwrap();
    xmltv_api_register().with_state(app)
}

async fn xml(router: &Router, viewer: &str, output: &str) -> String {
    let uri = format!("/xmltv.php?username={viewer}&password=pass&output={output}");
    let mut req = Request::get(uri).body(Body::empty()).unwrap();
    req.extensions_mut().insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
    let res = router.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    response_body_text(res).await
}

#[derive(Deserialize)]
struct Document {
    #[serde(rename = "$value")]
    entries: Vec<Entry>,
}
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Entry {
    Channel {
        #[serde(rename = "@id")]
        id: String,
    },
    Programme {
        #[serde(rename = "@channel")]
        channel: String,
        title: String,
    },
}

async fn check_document_order(output: &str) {
    let dir = tempfile::tempdir().unwrap();
    let router = published_guide(dir.path()).await;
    for (viewer, names) in [("limited", &["Alpha"][..]), ("all", &["Zulu", "Alpha"][..])] {
        let body = xml(&router, viewer, output).await;
        let doc: Document = quick_xml::de::from_str(&body).unwrap();
        let headers = names.iter().map(|&name| Entry::Channel { id: name.to_owned() });
        let airings =
            names.iter().map(|&name| Entry::Programme { channel: name.to_owned(), title: format!("{name} news") });
        assert_eq!(doc.entries, headers.chain(airings).collect::<Vec<_>>(), "{viewer} {output}");
    }
}

#[tokio::test]
async fn xtream_xmltv_declares_visible_channels_before_programmes() { check_document_order("xtream").await; }

#[tokio::test]
async fn m3u_xmltv_declares_visible_channels_before_programmes() { check_document_order("m3u").await; }
