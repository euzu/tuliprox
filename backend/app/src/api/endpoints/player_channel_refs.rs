//! Managed channel references in a player plugin answer.
//!
//! A player-audience rpc method never learns a virtual id and never learns who
//! called. It answers with objects of the shape
//!
//! ```json
//! {"managed_channel_ref": {"destination": "target", "name": "Main TV", "id": "…"}}
//! ```
//!
//! and the host replaces each one, before the answer leaves the server, with
//! `{"channel": {"virtual_id": 120345, "name": "NFL: Lions @ Bears", "logo": "…"}}`
//! of the caller's own target playlist. A reference that does not resolve for
//! this caller is removed: the whole element when the reference object sits in
//! an array, otherwise `"channel": null` with the reference member gone.
//!
//! Resolution needs three facts about the caller:
//!
//! - `destination`/`name` must be the caller's own target or an enabled input of
//!   the source that publishes it, so a plugin cannot point at another target.
//! - the item id is [`tuliprox_plugins::managed_item_id`] of the *calling* plugin
//!   plus that binding, so a plugin cannot reference another plugin's channels.
//! - the id must be a live item of the caller's target playlist and must pass the
//!   caller's own content filter, so a player never sees a channel it cannot play.
//!
//! The lookup index (`managed item id -> the published copies of that channel`) is
//! built on first use and cached on a `PlaylistStorageState` per target. An entry
//! is valid only for the playlist generation, the failover-group setting and the
//! item index epoch it was built from, so a rewritten playlist never serves a stale
//! index, and a target that is deleted or dropped from the memory cache loses its
//! index with its playlist. A builder that started before an invalidation cannot
//! publish its stale index: the epoch it read is no longer the current one.
//!
//! A resolved channel carries the logo the target's own output publishes for it:
//! the target's Xtream mapping decides whether the URL reaches the player as it is,
//! through this instance, or not at all.
//!
//! The index reads one view of the target: the Xtream view when the target has
//! one, else its M3U view, from the memory cache and from disk alike. A target
//! whose M3U output has its own filter can publish a channel only in the M3U
//! view; such a channel does not resolve, because the route cannot tell which
//! view the caller plays.
//!
//! A managed channel inside a failover group resolves to the virtual id players
//! actually see for it: the group's. The published group channel is the only item
//! of that group in the playlist and carries the representative's managed id, so
//! the scan keeps it whenever a member is managed, and every managed member of the
//! group resolves through it. A channel published in several playlist groups
//! resolves to the first copy the caller's filter allows.

use crate::{
    api::{
        auth_middleware::ApiUserContext,
        endpoints::{hls_api::user_allows_playlist_filter, v1_api_playlist::items::StoredPlaylistRecord},
        model::AppState,
    },
    model::ConfigTarget,
    repository::{iter_raw_m3u_target_playlist, iter_raw_xtream_target_playlist, ItemIndexKey, TargetItemIndex},
};
use axum::http::StatusCode;
use shared::model::{
    PlaylistItem, PlaylistItemType, TargetType, VirtualId, XtreamCluster, XtreamMappingOptions, XtreamPlaylistItem,
    MANAGED_CHANNEL_ID_PREFIX,
};
use std::{collections::HashMap, sync::Arc};
use tokio_stream::StreamExt;
use tuliprox_core::{model::ProxyUserCredentials, utils::prepare_xtream_resource_hosts};

/// Longest JSON nesting a reference is resolved at; a reference deeper than this
/// fails the call instead of leaking an unresolved object.
const MAX_REF_DEPTH: usize = 32;

/// Most references one answer may carry.
const MAX_CHANNEL_REFS: usize = 2000;

/// Scheme of an image reference a media-server input owns. A player never fetches one itself, so
/// the answer carries no logo for it.
const MEDIA_SERVER_URI_PREFIX: &str = "media-server://";

const REF_KEY: &str = "managed_channel_ref";
const CHANNEL_KEY: &str = "channel";

/// A refused resolution: the status and the stable error code.
type RefFailure = (StatusCode, &'static str);

/// What the failover group store says about one target playlist.
#[derive(Default)]
struct FailoverGroups {
    /// `(input name, input stream id)` of a member -> the virtual id of its group.
    member_groups: HashMap<(String, String), u32>,
    /// Group virtual id -> the managed member item ids that group publishes.
    group_members: HashMap<u32, Vec<String>>,
}

/// Resolves every `managed_channel_ref` of `result_json` against the caller's
/// target and returns the answer to send.
///
/// # Errors
/// `502` `too_many_channel_refs` when the answer nests too deep or carries too
/// many references, `500` `failed_reading_channels` when the caller's playlist
/// cannot be read.
pub(in crate::api) async fn resolve_channel_refs(
    app_state: &AppState,
    api_user: &ApiUserContext,
    plugin_id: &str,
    result_json: &str,
) -> Result<String, RefFailure> {
    let value: serde_json::Value =
        serde_json::from_str(result_json).map_err(|_| (StatusCode::BAD_GATEWAY, "invalid_plugin_answer"))?;
    match scan_refs(&value, 0) {
        // An answer without references is sent as the plugin wrote it.
        Ok(false) => return Ok(result_json.to_string()),
        Ok(true) => {}
        // A reference below the cap cannot be resolved without walking an
        // unbounded structure, so the answer is refused rather than leaked.
        Err(()) => return Err((StatusCode::BAD_GATEWAY, "too_many_channel_refs")),
    }
    let index = managed_index(app_state, &api_user.target).await?;
    let allowed = allowed_bindings(app_state, &api_user.target);
    let output = LogoOutput::for_target(app_state, &api_user.user, &api_user.target);
    let mut ctx =
        WalkCtx { plugin_id, index: &index, allowed: &allowed, user: &api_user.user, output: output.as_ref(), refs: 0 };
    let resolved = resolve_value(value, 0, false, &mut ctx).await?;
    match resolved {
        Some(value) => Ok(value.to_string()),
        // The root itself is never an array element, so this cannot happen.
        None => Ok(serde_json::Value::Null.to_string()),
    }
}

/// Whether `value` carries a reference at a depth the walk may touch, so an
/// answer without references never reads the playlist. `Err` when a reference
/// sits deeper than [`MAX_REF_DEPTH`].
fn scan_refs(value: &serde_json::Value, depth: usize) -> Result<bool, ()> {
    let too_deep = depth > MAX_REF_DEPTH;
    match value {
        serde_json::Value::Object(map) => {
            if map.contains_key(REF_KEY) {
                return if too_deep { Err(()) } else { Ok(true) };
            }
            for member in map.values() {
                if scan_refs(member, depth + 1)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        serde_json::Value::Array(items) => {
            for item in items {
                if scan_refs(item, depth + 1)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        _ => Ok(false),
    }
}

/// The `(destination, name)` bindings this caller may reference: the own target
/// and every enabled input of a source that publishes it.
fn allowed_bindings(app_state: &AppState, target: &ConfigTarget) -> Vec<(&'static str, String)> {
    let sources = app_state.app_config.sources.load();
    let mut allowed = vec![("target", target.name.clone())];
    for source in &sources.sources {
        // Targets are addressed by id: a target may carry the name of an input.
        if !source.targets.iter().any(|candidate| candidate.id == target.id) {
            continue;
        }
        for input_name in &source.inputs {
            let enabled = sources
                .inputs
                .iter()
                .find(|input| input.name.as_ref() == input_name.as_ref())
                .is_some_and(|input| input.enabled);
            let known = allowed
                .iter()
                .any(|(destination, name)| *destination == "input" && name.as_str() == input_name.as_ref());
            if enabled && !known {
                allowed.push(("input", input_name.to_string()));
            }
        }
    }
    allowed
}

/// The item id of a host-minted managed channel: `plugin:` plus 64 lowercase hex.
fn is_managed_id(id: &str) -> bool {
    id.strip_prefix(MANAGED_CHANNEL_ID_PREFIX).is_some_and(|hash| {
        hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    })
}

/// The caller's target index, from the cache when it was built for the playlist a
/// reader loads now.
async fn managed_index(app_state: &AppState, target: &ConfigTarget) -> Result<Arc<TargetItemIndex>, RefFailure> {
    // The epoch is read first: a build that started before an invalidation must not publish, and
    // the epoch that belongs to the generation read right after it is the one this build records.
    let epoch = app_state.playlists.item_index_epoch(&target.name);
    let key = ItemIndexKey {
        generation: app_state.playlists.failover_group_generation(&target.name),
        failover_groups: tuliprox_repository::target_stream_item::failover_groups_enabled(target),
        epoch,
    };
    if let Some(index) = app_state.playlists.item_index(&target.name, key) {
        return Ok(index);
    }
    // The group store is read first: a member that is not published as its own item
    // resolves through the group channel, which the playlist scan keeps for it.
    let groups = failover_groups(app_state, target, key.failover_groups).await;
    let items = collect_live_items(app_state, target, &groups).await?;
    let index: Arc<TargetItemIndex> = Arc::new(index_items(items, &groups));
    app_state.playlists.cache_item_index(&target.name, key, Arc::clone(&index));
    Ok(index)
}

/// Every live item of the target playlist, in playlist order, that the index needs:
/// the managed channels and the published group channel of every group carrying one.
async fn collect_live_items(
    app_state: &AppState,
    target: &ConfigTarget,
    groups: &FailoverGroups,
) -> Result<Vec<PlaylistItem>, RefFailure> {
    const FAILED: RefFailure = (StatusCode::INTERNAL_SERVER_ERROR, "failed_reading_channels");
    let keep = |item: &PlaylistItem| {
        is_managed_id(item.header.input_stream_id.as_ref())
            || groups.group_members.contains_key(&item.header.virtual_id.get())
    };
    let mut items = Vec::new();
    let mut from_memory = false;
    {
        let playlists = app_state.playlists.data.read().await;
        if let Some(storage) = playlists.get(target.name.as_str()) {
            // The preference of the disk path below: the Xtream view a target has, else its M3U view.
            if let Some(xtream) = &storage.xtream {
                from_memory = true;
                let (tree, _) = xtream.get_cluster(XtreamCluster::Live);
                for (_, record) in tree {
                    push_indexed(&mut items, record, &keep);
                }
            } else if let Some(tree) = &storage.m3u {
                from_memory = true;
                for (_, record) in tree {
                    push_indexed(&mut items, record, &keep);
                }
            }
        }
    }
    if from_memory {
        return Ok(items);
    }

    if target.has_output(TargetType::Xtream) {
        if let Some(mut records) =
            iter_raw_xtream_target_playlist(&app_state.app_config, target, XtreamCluster::Live).await
        {
            while let Some(entry) = records.next().await {
                push_indexed(&mut items, &entry.map_err(|_| FAILED)?, &keep);
            }
        }
    } else if let Some(mut records) =
        iter_raw_m3u_target_playlist(&app_state.app_config, target, Some(XtreamCluster::Live)).await
    {
        while let Some(entry) = records.next().await {
            push_indexed(&mut items, &entry.map_err(|_| FAILED)?, &keep);
        }
    }
    Ok(items)
}

fn push_indexed<R>(items: &mut Vec<PlaylistItem>, record: &R, keep: &dyn Fn(&PlaylistItem) -> bool)
where
    R: StoredPlaylistRecord,
    for<'a> PlaylistItem: From<&'a R>,
{
    if !record.item_type().is_cluster(XtreamCluster::Live) {
        return;
    }
    let item: PlaylistItem = PlaylistItem::from(record);
    if keep(&item) {
        items.push(item);
    }
}

/// What the failover group store says about the target, empty when the target does
/// not group its live channels.
async fn failover_groups(app_state: &AppState, target: &ConfigTarget, enabled: bool) -> FailoverGroups {
    if !enabled {
        return FailoverGroups::default();
    }
    let data =
        app_state.playlists.failover_groups.get_or_load(&app_state.app_config, &app_state.playlists, target).await;
    let mut groups = FailoverGroups::default();
    for group in data.groups.values() {
        let group_vid = group.group_vid.get();
        let mut managed_members = Vec::new();
        for member in &group.members {
            groups.member_groups.insert((member.input_name.to_string(), member.input_stream_id.to_string()), group_vid);
            if is_managed_id(&member.input_stream_id) {
                managed_members.push(member.input_stream_id.to_string());
            }
        }
        if !managed_members.is_empty() {
            groups.group_members.insert(group_vid, managed_members);
        }
    }
    // A copy of the group channel in another playlist group is published under an alias virtual id
    // and stands in for the same members, so a caller whose filter hides the primary copy still
    // resolves the channel it can see.
    for (alias_vid, group_vid) in &data.aliases {
        if let Some(managed_members) = groups.group_members.get(&group_vid.get()).cloned() {
            groups.group_members.insert(alias_vid.get(), managed_members);
        }
    }
    groups
}

/// Item id -> every published copy of that managed channel, ordered by the virtual id
/// players see. A grouped member takes the group channel: its virtual id, name and
/// logo, and the group item for the caller's content filter.
fn index_items(items: Vec<PlaylistItem>, groups: &FailoverGroups) -> TargetItemIndex {
    let mut index: TargetItemIndex = HashMap::new();
    let mut managed = Vec::new();
    // The published group channel is the single item of its group and stands in for every managed
    // member, representative and backup alike. It is indexed first, so it also names a member that is
    // published as an item of its own.
    for item in items {
        match groups.group_members.get(&item.header.virtual_id.get()) {
            Some(managed_members) => {
                for member_id in managed_members {
                    push_copy(&mut index, member_id, item.clone());
                }
            }
            None => managed.push(item),
        }
    }
    for item in managed {
        if !is_managed_id(item.header.input_stream_id.as_ref()) {
            continue;
        }
        let id = item.header.input_stream_id.to_string();
        let mut item = item;
        // A member that is published under its own virtual id still belongs to the group.
        if let Some(group_vid) = groups.member_groups.get(&(item.header.input_name.to_string(), id.clone())).copied() {
            item.header.virtual_id = VirtualId::new(group_vid);
        }
        push_copy(&mut index, &id, item);
    }
    index
}

/// Adds one copy of `item` under `id`, keeping the copies ordered by virtual id. Two
/// copies of one playlist group carry the same virtual id and collapse into one.
fn push_copy(index: &mut TargetItemIndex, id: &str, item: PlaylistItem) {
    let virtual_id = item.header.virtual_id.get();
    let copies = index.entry(id.to_string()).or_default();
    if copies.iter().any(|copy| copy.header.virtual_id.get() == virtual_id) {
        return;
    }
    let position = copies.partition_point(|copy| copy.header.virtual_id.get() <= virtual_id);
    copies.insert(position, item);
}

/// How a logo of the caller's target reaches a player: the target's own Xtream output mapping.
///
/// The mapping decides what a client may fetch. A provably public destination is published as it
/// is, a private one through this instance, and a blocked one not at all. A target without Xtream
/// output publishes no logo, because no mapping can prove a destination is safe to hand out.
struct LogoOutput {
    options: XtreamMappingOptions,
}

impl LogoOutput {
    /// The output mapping of `target` for `user`, `None` when the target has no Xtream output or the
    /// mapping has no server base URL to build a resource link from.
    fn for_target(app_state: &AppState, user: &ProxyUserCredentials, target: &ConfigTarget) -> Option<Self> {
        let output = target.get_xtream_output()?;
        let options = crate::model::xtream_mapping_option_from_target_options(
            target,
            output,
            &app_state.app_config,
            user,
            app_state.get_encrypt_secret(),
        )
        .ok()?;
        Some(Self { options })
    }

    /// The logo to publish for one resolved channel, `None` when there is none to publish.
    async fn logo(&self, item: &PlaylistItem) -> Option<String> {
        let logo = item.header.logo.as_ref();
        if logo.is_empty() || logo.starts_with(MEDIA_SERVER_URI_PREFIX) {
            return None;
        }
        // Classifies the destinations of the item once, so the mapping below needs no name lookup.
        prepare_xtream_resource_hosts(&XtreamPlaylistItem::from(item), &self.options).await;
        let url = self.options.get_resource_url(
            XtreamCluster::Live,
            PlaylistItemType::Live,
            item.header.virtual_id,
            logo,
            "logo",
        );
        (!url.is_empty()).then_some(url)
    }
}

struct WalkCtx<'a> {
    plugin_id: &'a str,
    index: &'a TargetItemIndex,
    allowed: &'a [(&'static str, String)],
    user: &'a ProxyUserCredentials,
    /// The output that publishes the logo of a resolved channel, absent when no output can.
    output: Option<&'a LogoOutput>,
    refs: usize,
}

impl WalkCtx<'_> {
    /// The `channel` object for one reference, `None` when it does not resolve
    /// for this caller.
    async fn resolve(&self, reference: &serde_json::Value) -> Option<serde_json::Value> {
        let reference = reference.as_object()?;
        let destination = reference.get("destination")?.as_str()?;
        let name = reference.get("name")?.as_str()?;
        let managed_id = reference.get("id")?.as_str()?;
        if !self.allowed.iter().any(|(allowed, binding)| *allowed == destination && binding == name) {
            return None;
        }
        let item_id = tuliprox_plugins::managed_item_id(self.plugin_id, destination, name, managed_id)?;
        // A channel published in several playlist groups resolves to the first copy the
        // caller's filter allows, so one hidden copy never hides the others.
        let item = self.index.get(&item_id)?.iter().find(|item| {
            self.user.allows_item_type(item.header.item_type) && user_allows_playlist_filter(self.user, item)
        })?;
        let mut resolved = serde_json::Map::with_capacity(3);
        resolved.insert("virtual_id".to_string(), serde_json::Value::from(item.header.virtual_id.get()));
        resolved.insert("name".to_string(), serde_json::Value::String(item.header.get_name().to_string()));
        if let Some(logo) = self.logo(item).await {
            resolved.insert("logo".to_string(), serde_json::Value::String(logo));
        }
        Some(serde_json::Value::Object(resolved))
    }

    /// The logo of `item` as the caller's own output publishes it, `None` when there is none.
    async fn logo(&self, item: &PlaylistItem) -> Option<String> {
        let output = self.output.as_ref()?;
        output.logo(item).await
    }
}

/// Rebuilds `value` with every reference replaced. `None` means the value is an
/// array element whose reference did not resolve and must be dropped.
async fn resolve_value(
    value: serde_json::Value,
    depth: usize,
    in_array: bool,
    ctx: &mut WalkCtx<'_>,
) -> Result<Option<serde_json::Value>, RefFailure> {
    match value {
        serde_json::Value::Array(items) => {
            let mut kept = Vec::with_capacity(items.len());
            for item in items {
                if let Some(item) = Box::pin(resolve_value(item, depth + 1, true, ctx)).await? {
                    kept.push(item);
                }
            }
            Ok(Some(serde_json::Value::Array(kept)))
        }
        serde_json::Value::Object(mut map) => {
            if let Some(reference) = map.remove(REF_KEY) {
                ctx.refs = ctx.refs.saturating_add(1);
                if ctx.refs > MAX_CHANNEL_REFS || depth > MAX_REF_DEPTH {
                    return Err((StatusCode::BAD_GATEWAY, "too_many_channel_refs"));
                }
                match ctx.resolve(&reference).await {
                    Some(channel) => {
                        map.insert(CHANNEL_KEY.to_string(), channel);
                    }
                    None if in_array => return Ok(None),
                    None => {
                        map.insert(CHANNEL_KEY.to_string(), serde_json::Value::Null);
                    }
                }
            }
            let mut out = serde_json::Map::with_capacity(map.len());
            for (key, member) in map {
                if let Some(member) = Box::pin(resolve_value(member, depth + 1, false, ctx)).await? {
                    out.insert(key, member);
                }
            }
            Ok(Some(serde_json::Value::Object(out)))
        }
        other => Ok(Some(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, vid: u32, name: &str, logo: &str) -> PlaylistItem {
        let mut item = PlaylistItem { header: shared::model::PlaylistItemHeader::default() };
        item.header.input_stream_id = id.into();
        item.header.virtual_id = shared::model::VirtualId::new(vid);
        item.header.name = name.into();
        item.header.title = name.into();
        item.header.logo = logo.into();
        item.header.item_type = shared::model::PlaylistItemType::Live;
        item.header.xtream_cluster = XtreamCluster::Live;
        item.header.input_name = "input-a".into();
        item
    }

    /// A walk over `value` with one allowed target binding and one indexed item.
    async fn walk(value: serde_json::Value, indexed: Vec<PlaylistItem>) -> Result<serde_json::Value, RefFailure> {
        walk_as(value, indexed, &ProxyUserCredentials::default()).await
    }

    /// A walk over `value` for `user`.
    async fn walk_as(
        value: serde_json::Value,
        indexed: Vec<PlaylistItem>,
        user: &ProxyUserCredentials,
    ) -> Result<serde_json::Value, RefFailure> {
        let allowed = vec![("target", "main".to_string())];
        let index = index_items(indexed, &FailoverGroups::default());
        let mut ctx = WalkCtx { plugin_id: "demo", index: &index, allowed: &allowed, user, output: None, refs: 0 };
        Ok(resolve_value(value, 0, false, &mut ctx).await?.unwrap_or(serde_json::Value::Null))
    }

    fn reference(id: &str) -> serde_json::Value {
        serde_json::json!({ "managed_channel_ref": { "destination": "target", "name": "main", "id": id } })
    }

    fn managed_item(managed_id: &str, vid: u32) -> PlaylistItem {
        let id = tuliprox_plugins::managed_item_id("demo", "target", "main", managed_id).expect("id");
        item(&id, vid, "Channel", "")
    }

    #[test]
    fn a_managed_id_is_the_host_minted_shape_only() {
        let hash = "a".repeat(64);
        assert!(is_managed_id(&format!("plugin:{hash}")));
        assert!(!is_managed_id("plugin:"));
        assert!(!is_managed_id(&format!("plugin:{}", "A".repeat(64))));
        assert!(!is_managed_id(&format!("plugin:{}", "a".repeat(63))));
        assert!(!is_managed_id("provider:1"));
    }

    #[tokio::test]
    async fn a_resolved_reference_replaces_the_member_and_an_unresolved_one_is_removed() {
        let resolved = walk(
            serde_json::json!([{ "a": 1, "managed_channel_ref": reference("known")["managed_channel_ref"].clone() }]),
            vec![managed_item("known", 77)],
        )
        .await
        .unwrap();
        assert_eq!(resolved, serde_json::json!([{ "a": 1, "channel": { "virtual_id": 77, "name": "Channel" } }]));

        // In an array the whole element goes; outside it the channel is null and the
        // reference member is gone.
        let dropped = walk(
            serde_json::json!([
                { "a": 1, "managed_channel_ref": reference("unknown")["managed_channel_ref"].clone() },
                { "a": 2 }
            ]),
            vec![managed_item("known", 77)],
        )
        .await
        .unwrap();
        assert_eq!(dropped, serde_json::json!([{ "a": 2 }]));
        let nulled = walk(reference("unknown"), vec![managed_item("known", 77)]).await.unwrap();
        assert_eq!(nulled, serde_json::json!({ "channel": null }));
    }

    #[tokio::test]
    async fn a_failed_walk_keeps_the_count_and_depth_caps() {
        let too_many: Vec<serde_json::Value> =
            (0..=MAX_CHANNEL_REFS).map(|_| reference("known")["managed_channel_ref"].clone()).collect();
        // Each element is the bare reference object, the shape a plugin writes.
        let too_many: Vec<serde_json::Value> =
            too_many.into_iter().map(|inner| serde_json::json!({ "managed_channel_ref": inner })).collect();
        let refused = walk(serde_json::Value::Array(too_many), vec![managed_item("known", 7)]).await.unwrap_err();
        assert_eq!(refused, (StatusCode::BAD_GATEWAY, "too_many_channel_refs"));

        let mut deep = reference("known");
        for _ in 0..=MAX_REF_DEPTH {
            deep = serde_json::json!([deep]);
        }
        let refused = walk(deep, vec![managed_item("known", 7)]).await.unwrap_err();
        assert_eq!(refused, (StatusCode::BAD_GATEWAY, "too_many_channel_refs"));

        // Exactly at the caps is fine: MAX_CHANNEL_REFS references at MAX_REF_DEPTH - 1.
        let at_cap: Vec<serde_json::Value> = (0..MAX_CHANNEL_REFS).map(|_| reference("known")).collect();
        let resolved = walk(serde_json::Value::Array(at_cap), vec![managed_item("known", 7)]).await.unwrap();
        assert_eq!(resolved.as_array().map(Vec::len), Some(MAX_CHANNEL_REFS));
    }

    #[test]
    fn the_index_keeps_every_copy_ordered_by_the_virtual_id_players_see() {
        let hash = format!("plugin:{}", "b".repeat(64));
        let index = index_items(
            vec![item(&hash, 900, "Group copy", "https://logo/1.png"), item(&hash, 100, "Group", "https://logo/2.png")],
            &FailoverGroups::default(),
        );
        assert_eq!(index.len(), 1);
        let copies = index.get(&hash).expect("indexed");
        assert_eq!(
            copies.iter().map(|copy| copy.header.virtual_id.get()).collect::<Vec<_>>(),
            vec![100, 900],
            "every group copy is kept, lowest virtual id first"
        );
        assert_eq!(copies[0].header.get_name().as_ref(), "Group");
    }

    #[tokio::test]
    async fn a_copy_the_filter_denies_does_not_hide_a_visible_copy() {
        let id = tuliprox_plugins::managed_item_id("demo", "target", "main", "any").expect("id");
        let mut denied = item(&id, 100, "Sports", "");
        denied.header.group = "Sports".into();
        let mut allowed = item(&id, 200, "Featured", "");
        allowed.header.group = "Featured".into();

        let mut user = ProxyUserCredentials::default();
        user.t_filter =
            Some(Arc::new(shared::foundation::get_filter(r#"Group != "Sports""#, None).expect("filter parses")));

        let resolved = walk_as(reference("any"), vec![denied, allowed], &user).await.expect("walk");

        assert_eq!(resolved["channel"]["virtual_id"], serde_json::json!(200), "the visible copy is used");
        assert_eq!(resolved["channel"]["name"], serde_json::json!("Featured"));
    }

    #[test]
    fn a_managed_member_of_a_group_resolves_to_the_published_group_channel() {
        // The group channel is the only published item of the group and carries the
        // representative's managed id; both members resolve to it.
        let representative = format!("plugin:{}", "c".repeat(64));
        let backup = format!("plugin:{}", "e".repeat(64));
        let provider = "12345";
        let group = item(&representative, 555, "Group", "https://logo/group.png");
        let groups = FailoverGroups {
            member_groups: HashMap::from([
                (("input-a".to_string(), representative.clone()), 555),
                (("input-a".to_string(), backup.clone()), 555),
            ]),
            group_members: HashMap::from([(555, vec![representative.clone(), backup.clone()])]),
        };

        let index = index_items(vec![group.clone(), item(provider, 700, "Provider", "")], &groups);

        assert_eq!(index.len(), 2, "the provider item is not indexed");
        for member in [&representative, &backup] {
            let copies = index.get(member).expect("member resolves");
            assert_eq!(copies.len(), 1);
            assert_eq!(copies[0].header.virtual_id.get(), 555, "{member}");
            assert_eq!(copies[0].header.get_name().as_ref(), "Group", "{member}");
        }
    }

    #[test]
    fn the_published_group_channel_names_a_member_published_on_its_own() {
        let member = format!("plugin:{}", "a".repeat(64));
        let groups = FailoverGroups {
            member_groups: HashMap::from([(("input-a".to_string(), member.clone()), 555)]),
            group_members: HashMap::from([(555, vec![member.clone()])]),
        };

        // The member item comes first, the group channel second.
        let index = index_items(vec![item(&member, 777, "Member", ""), item(&member, 555, "Group", "")], &groups);

        let copies = index.get(&member).expect("indexed");
        assert_eq!(copies.len(), 1);
        assert_eq!(copies[0].header.virtual_id.get(), 555);
        assert_eq!(copies[0].header.get_name().as_ref(), "Group");
    }

    #[test]
    fn a_member_published_under_its_own_virtual_id_takes_the_group_virtual_id() {
        let member = format!("plugin:{}", "f".repeat(64));
        let groups = FailoverGroups {
            member_groups: HashMap::from([(("input-a".to_string(), member.clone()), 555)]),
            group_members: HashMap::new(),
        };

        let index = index_items(vec![item(&member, 777, "Member", "")], &groups);

        let copies = index.get(&member).expect("indexed");
        assert_eq!(copies[0].header.virtual_id.get(), 555, "players see the group's id");
    }
}
