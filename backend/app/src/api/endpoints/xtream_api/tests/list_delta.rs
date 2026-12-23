use super::{
    super::{xtream_player_api_get, xtream_player_api_inner},
    list_etag::{env, ListEtagEnv},
    response_body_text, short_epg_live_item,
};
use crate::{
    api::{endpoints::list_etag::ListRequest, model::UserApiRequest},
    auth::Fingerprint,
    model::XC_ACTION_GET_LIVE_STREAMS,
    repository::BPlusTree,
};
use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::Value;
use shared::{
    model::{VirtualId, XtreamPlaylistItem},
    utils::Internable,
};
use std::sync::Arc;

type Entry = (u32, u32, &'static str, &'static str);

/// Ten channels are enough for a single change to be sent as a delta.
const CHANNELS: [Entry; 10] = [
    (11, 1, "One", "News"),
    (12, 2, "Two", "News"),
    (13, 3, "Three", "Sports"),
    (14, 4, "Four", "Sports"),
    (15, 5, "Five", "Sports"),
    (16, 6, "Six", "Kids"),
    (17, 7, "Seven", "Kids"),
    (18, 8, "Eight", "Kids"),
    (19, 9, "Nine", "Kids"),
    (20, 10, "Ten", "Kids"),
];

fn channel((id, number, name, group): Entry) -> XtreamPlaylistItem {
    XtreamPlaylistItem {
        virtual_id: VirtualId::new(id),
        channel_no: number,
        name: name.intern(),
        title: name.intern(),
        group: group.intern(),
        ..short_epg_live_item()
    }
}

fn publish_items(env: &ListEtagEnv, items: impl IntoIterator<Item = XtreamPlaylistItem>) {
    let mut tree = BPlusTree::new();
    for item in items {
        tree.insert(item.virtual_id.get(), item);
    }
    tree.store_with_index(&env.live_db, |item: &XtreamPlaylistItem| item.channel_no).expect("store live db");
}

fn publish(env: &ListEtagEnv, entries: &[Entry]) { publish_items(env, entries.iter().copied().map(channel)); }

async fn request(env: &ListEtagEnv, username: &str, tag: Option<&str>, accept: Option<&'static str>) -> Response {
    let request = UserApiRequest {
        username: username.to_string(),
        password: "pass".to_string(),
        action: XC_ACTION_GET_LIVE_STREAMS.to_string(),
        ..UserApiRequest::default()
    };
    let mut headers = HeaderMap::new();
    if let Some(accept) = accept {
        headers.insert("a-im", HeaderValue::from_static(accept));
    }
    if let Some(tag) = tag {
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_str(tag).expect("tag"));
    }
    let fingerprint =
        Fingerprint::new("fp".to_string(), "127.0.0.1".to_string(), "127.0.0.1:5001".parse().expect("addr"));
    let list_request = ListRequest::new(&env.app_state.list_etag, &env.app_state.app_config, Some(&headers));
    xtream_player_api_inner(&fingerprint, request, &env.app_state, &list_request).await.into_response()
}

fn header_text(response: &Response, name: &str) -> Option<String> {
    response.headers().get(name).map(|value| value.to_str().expect("text header").to_string())
}

async fn json_of(response: Response) -> Value {
    serde_json::from_str(&response_body_text(response).await.expect("body")).expect("valid JSON")
}

fn id_of(item: &Value) -> u64 { item["stream_id"].as_u64().expect("stream id") }

/// A client that follows the guide in `docs/src/player-api-delta.md`.
#[derive(Default)]
struct Client {
    items: Vec<Value>,
    tag: Option<String>,
}

impl Client {
    async fn sync(&mut self, env: &ListEtagEnv) -> StatusCode {
        let answer = request(env, "alice", self.tag.as_deref(), Some("item-delta")).await;
        let (status, tag) = (answer.status(), header_text(&answer, "etag"));
        match status {
            StatusCode::NOT_MODIFIED => {
                assert_eq!(tag, self.tag);
                assert_eq!(response_body_text(answer).await.expect("body"), "");
            }
            StatusCode::IM_USED => {
                assert_eq!(header_text(&answer, "im").as_deref(), Some("item-delta"));
                assert_eq!(header_text(&answer, "delta-base"), self.tag);
                assert_eq!(header_text(&answer, "cache-control").as_deref(), Some("private, no-store"));
                self.tag = tag;
                let delta = json_of(answer).await;
                for item in delta["changed"].as_array().expect("changed") {
                    if let Some(known) = self.items.iter_mut().find(|known| id_of(known) == id_of(item)) {
                        *known = item.clone();
                    } else {
                        assert!(delta.get("order").is_some(), "a new item needs a place");
                        self.items.push(item.clone());
                    }
                }
                let removed: Vec<u64> = serde_json::from_value(delta["removed"].clone()).expect("removed");
                self.items.retain(|item| !removed.contains(&id_of(item)));
                if let Some(order) = delta.get("order") {
                    let order: Vec<(u64, u64)> = serde_json::from_value(order.clone()).expect("order");
                    for item in &mut self.items {
                        let (_, number) = order.iter().find(|(id, _)| *id == id_of(item)).expect("listed");
                        item["num"] = Value::from(*number);
                    }
                    self.items.sort_by_key(|item| order.iter().position(|(id, _)| *id == id_of(item)));
                }
            }
            StatusCode::OK => {
                self.tag = tag;
                self.items = json_of(answer).await.as_array().expect("list").clone();
            }
            other => panic!("unexpected status {other}"),
        }
        let full = json_of(request(env, "alice", None, None).await).await;
        assert_eq!(Value::from(self.items.clone()), full, "the client holds the published list");
        status
    }
}

#[tokio::test]
async fn a_client_follows_every_change_of_the_list() {
    let env = env();
    publish(&env, &CHANNELS);
    let mut client = Client::default();
    assert_eq!(client.sync(&env).await, StatusCode::OK);
    assert_eq!(client.items.len(), 10);
    assert_eq!(client.sync(&env).await, StatusCode::NOT_MODIFIED);

    publish(&env, &CHANNELS);
    assert_eq!(client.sync(&env).await, StatusCode::NOT_MODIFIED, "written again without a change");

    let mut list = CHANNELS.to_vec();
    list.push((21, 11, "Eleven", "Kids"));
    publish(&env, &list);
    assert_eq!(client.sync(&env).await, StatusCode::IM_USED, "added");

    list[4].2 = "Five HD";
    publish(&env, &list);
    assert_eq!(client.sync(&env).await, StatusCode::IM_USED, "changed");

    list.remove(1);
    publish(&env, &list);
    assert_eq!(client.sync(&env).await, StatusCode::IM_USED, "removed");

    (list[2].1, list[3].1) = (list[3].1, list[2].1);
    publish(&env, &list);
    assert_eq!(client.sync(&env).await, StatusCode::IM_USED, "moved");

    for entry in &mut list[..6] {
        entry.3 = "Other";
    }
    publish(&env, &list);
    assert_eq!(client.sync(&env).await, StatusCode::OK, "most of the list changed");
    assert_eq!(client.sync(&env).await, StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn a_delta_holds_only_what_changed() {
    let env = env();
    publish(&env, &CHANNELS);
    let first = header_text(&request(&env, "alice", None, Some("item-delta")).await, "etag").expect("tag");

    let mut list = CHANNELS.to_vec();
    list[0].2 = "One HD";
    publish(&env, &list);
    let renamed = request(&env, "alice", Some(&first), Some("vcdiff, Item-Delta;q=0.5")).await;
    assert_eq!(renamed.status(), StatusCode::IM_USED);
    let second = header_text(&renamed, "etag").expect("tag");
    let delta = json_of(renamed).await;
    assert_eq!(delta["changed"].as_array().expect("changed").iter().map(id_of).collect::<Vec<_>>(), [11]);
    assert_eq!(delta["removed"], Value::Array(Vec::new()));
    assert_eq!(delta.get("order"), None);

    (list[0].1, list[1].1) = (2, 1);
    publish(&env, &list);
    let moved = json_of(request(&env, "alice", Some(&second), Some("item-delta")).await).await;
    assert_eq!(moved["changed"], Value::Array(Vec::new()));
    assert_eq!(moved["order"][0], serde_json::json!([12, 1]));

    list.remove(9);
    publish(&env, &list);
    let both = json_of(request(&env, "alice", Some(&first), Some("item-delta")).await).await;
    assert_eq!(both["changed"].as_array().expect("changed").iter().map(id_of).collect::<Vec<_>>(), [11]);
    assert_eq!(both["removed"], serde_json::json!([20]));
}

#[tokio::test]
async fn an_item_that_leaves_the_bouquet_is_removed_for_the_user() {
    let env = env();
    let directory = env.dir.path().join("user_config").join("alice");
    std::fs::create_dir_all(&directory).expect("user directory");
    std::fs::write(directory.join("xtream_live_bouquet.json"), r#"[{"id":1,"name":"Kids"},{"id":2,"name":"Sports"}]"#)
        .expect("bouquet");
    publish(&env, &CHANNELS);
    let mut client = Client::default();
    assert_eq!(client.sync(&env).await, StatusCode::OK);
    assert_eq!(client.items.len(), 8);

    let mut list = CHANNELS.to_vec();
    list[9].3 = "News";
    list[0].3 = "Sports";
    publish(&env, &list);
    let tag = client.tag.clone();
    assert_eq!(client.sync(&env).await, StatusCode::IM_USED);
    let delta = json_of(request(&env, "alice", tag.as_deref(), Some("item-delta")).await).await;
    assert_eq!(delta["changed"].as_array().expect("changed").iter().map(id_of).collect::<Vec<_>>(), [11]);
    assert_eq!(delta["removed"], serde_json::json!([20]));

    std::fs::write(directory.join("xtream_live_bouquet.json"), r#"[{"id":1,"name":"Kids"}]"#).expect("bouquet");
    assert_eq!(client.sync(&env).await, StatusCode::OK, "another bouquet is another list");
}

#[tokio::test]
async fn unknown_and_foreign_tags_get_the_full_list() {
    let env = env();
    publish(&env, &CHANNELS);
    let alice = header_text(&request(&env, "alice", None, Some("item-delta")).await, "etag").expect("tag");
    for (user, tag) in [("alice", "W/\"1-0\""), ("alice", "nonsense"), ("alice", "*"), ("carol", alice.as_str())] {
        let answer = request(&env, user, Some(tag), Some("item-delta")).await;
        assert_eq!(answer.status(), StatusCode::OK, "{user} {tag}");
        assert_eq!(json_of(answer).await.as_array().expect("list").len(), 10);
    }
    let two = format!("W/\"1-0\", {alice}");
    assert_eq!(request(&env, "alice", Some(&two), Some("item-delta")).await.status(), StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn a_client_without_the_header_never_gets_a_delta() {
    let env = env();
    publish(&env, &CHANNELS);
    let state = env.live_db.with_extension("changes");
    assert_eq!(request(&env, "alice", None, None).await.status(), StatusCode::OK);
    assert!(!state.exists(), "nobody asked for changes yet");
    let tag = header_text(&request(&env, "alice", None, Some("item-delta")).await, "etag").expect("tag");
    assert!(state.exists());
    let mut list = CHANNELS.to_vec();
    list[0].2 = "One HD";
    publish(&env, &list);
    for accept in [None, Some("vcdiff")] {
        assert_eq!(request(&env, "alice", Some(&tag), accept).await.status(), StatusCode::OK);
    }
}

#[tokio::test]
async fn a_damaged_state_makes_clients_load_the_list_again() {
    let env = env();
    publish(&env, &CHANNELS);
    let mut client = Client::default();
    client.sync(&env).await;
    std::fs::write(env.live_db.with_extension("changes"), b"broken").expect("break the state");
    assert_eq!(client.sync(&env).await, StatusCode::OK);
    assert_eq!(client.sync(&env).await, StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn a_lost_index_makes_clients_load_the_list_again() {
    let env = env();
    let mut list = CHANNELS.to_vec();
    (list[0].1, list[9].1) = (list[9].1, list[0].1);
    publish(&env, &list);
    let mut client = Client::default();
    client.sync(&env).await;
    // The playlist itself is untouched, but without the index its order is another one.
    std::fs::remove_file(crate::repository::get_file_path_for_db_index(&env.live_db)).expect("remove the index");
    assert_eq!(client.sync(&env).await, StatusCode::OK);
    assert_eq!(client.sync(&env).await, StatusCode::NOT_MODIFIED);
    publish(&env, &list);
    assert_eq!(client.sync(&env).await, StatusCode::OK);
}

#[tokio::test]
async fn an_unreadable_index_makes_clients_load_the_list_again() {
    let env = env();
    publish(&env, &CHANNELS);
    let mut client = Client::default();
    client.sync(&env).await;
    std::fs::write(crate::repository::get_file_path_for_db_index(&env.live_db), b"broken").expect("break the index");
    assert_eq!(client.sync(&env).await, StatusCode::OK);
}

#[tokio::test]
async fn a_delta_names_the_tag_it_starts_from() {
    let env = env();
    publish(&env, &CHANNELS);
    let tag = header_text(&request(&env, "alice", None, Some("item-delta")).await, "etag").expect("tag");
    let mut list = CHANNELS.to_vec();
    list[0].2 = "Uno";
    publish(&env, &list);
    let several = format!("W/\"1-0\", {tag}");
    let answer = request(&env, "alice", Some(&several), Some("item-delta")).await;
    assert_eq!((answer.status(), header_text(&answer, "delta-base")), (StatusCode::IM_USED, Some(tag.clone())));
    let refused = request(&env, "alice", Some(&tag), Some("item-delta;q=0")).await;
    assert_eq!((refused.status(), header_text(&refused, "im")), (StatusCode::OK, None));
}

#[tokio::test]
async fn a_new_password_or_filter_makes_clients_load_the_list_again() {
    let env = env();
    publish(&env, &CHANNELS);
    let tag = header_text(&request(&env, "alice", None, Some("item-delta")).await, "etag").expect("tag");
    let mut proxy = (*env.app_state.app_config.api_proxy.load_full().expect("api proxy")).clone();
    let credentials = Arc::make_mut(&mut proxy.user[0].credentials[0]);
    credentials.t_filter = Some(Arc::new(shared::foundation::get_filter("Chno <= 3", None).expect("filter")));
    env.app_state.app_config.api_proxy.store(Some(Arc::new(proxy)));
    let filtered = request(&env, "alice", Some(&tag), Some("item-delta")).await;
    assert_eq!(filtered.status(), StatusCode::OK);
    let tag = header_text(&filtered, "etag").expect("tag");
    assert_eq!(json_of(filtered).await.as_array().expect("list").len(), 3);

    // The filter reads the number, so a move alone can make a channel visible.
    let mut list = CHANNELS.to_vec();
    (list[2].1, list[8].1) = (list[8].1, list[2].1);
    publish(&env, &list);
    let moved = request(&env, "alice", Some(&tag), Some("item-delta")).await;
    assert_eq!(moved.status(), StatusCode::OK);
    let ids: Vec<u64> = json_of(moved).await.as_array().expect("list").iter().map(id_of).collect();
    assert_eq!(ids, [11, 12, 19]);
}

#[tokio::test]
async fn only_get_returns_a_delta() {
    let env = env();
    publish(&env, &CHANNELS);
    let tag = header_text(&request(&env, "alice", None, Some("item-delta")).await, "etag").expect("tag");
    let mut list = CHANNELS.to_vec();
    list[0].2 = "One HD";
    publish(&env, &list);
    for (method, expected) in [(Method::HEAD, StatusCode::OK), (Method::GET, StatusCode::IM_USED)] {
        let mut headers = HeaderMap::new();
        headers.insert("a-im", HeaderValue::from_static("item-delta"));
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_str(&tag).expect("tag"));
        let fingerprint =
            Fingerprint::new("fp".to_string(), "127.0.0.1".to_string(), "127.0.0.1:5001".parse().expect("addr"));
        let query = UserApiRequest {
            username: "alice".to_string(),
            password: "pass".to_string(),
            action: XC_ACTION_GET_LIVE_STREAMS.to_string(),
            ..UserApiRequest::default()
        };
        let answer =
            xtream_player_api_get(method, fingerprint, headers, State(Arc::clone(&env.app_state)), Query(query)).await;
        assert_eq!(answer.into_response().status(), expected);
    }
}
