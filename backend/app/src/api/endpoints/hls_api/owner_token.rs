#![allow(clippy::wildcard_imports)]
use super::*;
use crate::processing::parser::hls::{
    build_hls_resource_uri, create_hls_resource_token, HlsManifestSource, HlsResourceKind, HlsResourceToken,
};
use tuliprox_core::model::ProviderBindingTag;

/// Which request reaches `handle_hls_stream_request`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::api) enum HlsRequestStage<'a> {
    /// Entry route: the URL is normalized and a media playlist may be wrapped in a master.
    Entry,
    /// Refresh of a sealed manifest token; the URL is used exactly as sealed.
    Variant { source: HlsManifestSource, origin_provider: Option<&'a str>, origin_member_vid: Option<u32> },
    /// Manifest token without an explicit kind (issued before tokens carried one);
    /// behaves like the token route did before.
    LegacyVariant,
}

impl HlsRequestStage<'_> {
    pub(in crate::api) const fn normalizes_url(self) -> bool { !matches!(self, Self::Variant { .. }) }
}

/// How a Stalker manifest fetch obtains its URL for the selected account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::api) enum StalkerManifestUrl {
    /// Resolve a fresh link for the selected account.
    Resolve,
    /// The sealed URL already belongs to the selected account.
    Accept,
    /// The sealed URL belongs to another account.
    Reject,
}

/// An entry refresh carries no account-bound URL; a sealed variant URL is only valid for its origin account. A legacy
/// token does not say whether it holds the entry or a variant, so it is rejected and the player refetches its master.
pub(in crate::api) fn stalker_manifest_url(stage: HlsRequestStage<'_>, selected_provider: &str) -> StalkerManifestUrl {
    match stage {
        HlsRequestStage::Entry => StalkerManifestUrl::Resolve,
        HlsRequestStage::LegacyVariant => StalkerManifestUrl::Reject,
        HlsRequestStage::Variant { origin_provider, .. } => {
            if origin_provider == Some(selected_provider) {
                StalkerManifestUrl::Accept
            } else {
                StalkerManifestUrl::Reject
            }
        }
    }
}

/// Portal stream id and kind for a Stalker HLS entry; `None` when the stream ref is not a portal id.
pub(in crate::api) fn stalker_hls_stream(
    stream_ref: &str,
    is_archive: bool,
) -> Option<(u32, shared::model::StalkerStreamKind)> {
    let kind =
        if is_archive { shared::model::StalkerStreamKind::Archive } else { shared::model::StalkerStreamKind::Live };
    stream_ref.parse::<u32>().ok().map(|provider_id| (provider_id, kind))
}

/// Appends the provider session cookie stored on the user session to a manifest request.
pub(in crate::api) fn append_user_session_provider_headers(
    headers: &mut HeaderMap,
    provider_session_headers: &HashMap<String, String>,
) {
    if let Some(cookie) =
        provider_session_headers.get(header::COOKIE.as_str()).and_then(|value| HeaderValue::from_str(value).ok())
    {
        headers.insert(header::COOKIE, cookie);
    }
}

/// True when an entry media playlist should be answered with a single-variant master.
pub(in crate::api) fn hls_media_playlist_wrap_enabled(
    app_state: &Arc<AppState>,
    target: &ConfigTarget,
    input: &ConfigInput,
    user: &ProxyUserCredentials,
) -> bool {
    app_state.app_config.config.load().get_hls_wrap_media_playlist()
        && !hls_cache_enabled_for_user(app_state, target, input, user)
}

pub(in crate::api) struct HlsMediaPlaylistWrap<'a> {
    pub(in crate::api) app_state: &'a Arc<AppState>,
    pub(in crate::api) user: &'a ProxyUserCredentials,
    pub(in crate::api) base_url: &'a str,
    pub(in crate::api) target_id: u16,
    pub(in crate::api) input: &'a ConfigInput,
    pub(in crate::api) virtual_id: u32,
    pub(in crate::api) session_token: &'a str,
    /// Pre-redirect upstream request URL; sealed into the variant token and used as hand-off key.
    pub(in crate::api) sealed_url: &'a str,
    pub(in crate::api) provider: &'a Arc<str>,
    pub(in crate::api) binding_tag: Option<ProviderBindingTag>,
    pub(in crate::api) known_bitrate_bps: Option<u32>,
    pub(in crate::api) stream_ref: Option<&'a str>,
}

/// Stores the rewritten media playlist for the immediate variant request and renders the
/// single-variant master whose only URI is a sealed `Manifest(Entry)` token.
pub(in crate::api) async fn wrap_media_playlist(wrap: HlsMediaPlaylistWrap<'_>, rewritten_media: String) -> String {
    let HlsMediaPlaylistWrap {
        app_state,
        user,
        base_url,
        target_id,
        input,
        virtual_id,
        session_token,
        sealed_url,
        provider,
        binding_tag,
        known_bitrate_bps,
        stream_ref,
    } = wrap;
    app_state.hls.playlist_handoff.insert(
        session_token,
        sealed_url,
        rewritten_media,
        Arc::clone(provider),
        binding_tag,
    );

    let encrypt_secret = app_state.get_encrypt_secret();
    let token = create_hls_resource_token(
        &encrypt_secret,
        Some(session_token),
        sealed_url,
        Some(HlsResourceKind::Manifest(HlsManifestSource::Entry)),
        Some(provider),
        None,
    );
    let variant_uri = build_hls_resource_uri(base_url, user, target_id, input.id, virtual_id, &token);

    let database_bitrate_bps = match stream_ref {
        Some(stream_ref) if HlsMasterBandwidth::new(known_bitrate_bps).is_unknown() => {
            match load_input_live_bitrate_bps(&app_state.app_config, input, stream_ref).await {
                Ok(bitrate_bps) => bitrate_bps,
                Err(err) => {
                    warn!("HLS entry live bitrate lookup failed; using fallback: input_id={} error={err}", input.id);
                    None
                }
            }
        }
        _ => None,
    };
    let selection = HlsMasterBandwidthSelection::resolve(known_bitrate_bps, database_bitrate_bps);
    HlsSingleVariantMasterPlaylist::new(selection.bandwidth(), variant_uri).render()
}

/// Output scope an entry route checks before content filters.
#[derive(Debug, Clone, Copy)]
pub(in crate::api) enum HlsEntryOutputScope {
    ItemType(PlaylistItemType),
    /// Xtream timeshift plays the live item as archive.
    LiveCluster,
}

/// Content access check of the entry routes: output cluster or item type, then the user's `t_filter`.
pub(in crate::api) fn user_allows_entry_content<T>(
    user: &ProxyUserCredentials,
    scope: HlsEntryOutputScope,
    item: &T,
) -> bool
where
    for<'a> shared::model::PlaylistItem: From<&'a T>,
{
    user_allows_entry_output(user, scope) && user_allows_entry_filter(user, item)
}

/// Whether the user's output clusters allow this entry scope.
pub(in crate::api) fn user_allows_entry_output(user: &ProxyUserCredentials, scope: HlsEntryOutputScope) -> bool {
    match scope {
        HlsEntryOutputScope::ItemType(item_type) => user.allows_item_type(item_type),
        HlsEntryOutputScope::LiveCluster => user.allows_cluster(XtreamCluster::Live),
    }
}

/// Whether the user's content filter allows `item`.
pub(in crate::api) fn user_allows_entry_filter<T>(user: &ProxyUserCredentials, item: &T) -> bool
where
    for<'a> shared::model::PlaylistItem: From<&'a T>,
{
    user_allows_playlist_filter(user, &shared::model::PlaylistItem::from(item))
}

pub(in crate::api) fn user_allows_playlist_filter(
    user: &ProxyUserCredentials,
    item: &shared::model::PlaylistItem,
) -> bool {
    user.t_filter.is_none() || user.allows_content(item)
}

/// Checks that a sealed session token belongs to the requesting user, `virtual_id` and user agent.
/// Only the client IP may differ: that is the identity change the sealed token survives.
/// A header token carries no client identity: it matches only a request that
/// carries the same header id. Classic hints match as before.
pub(super) fn hls_session_hint_matches_requester(
    fingerprint: &Fingerprint,
    username: &str,
    virtual_id: u32,
    hint: &str,
) -> bool {
    fn without_first_component(identity: &str) -> Option<&str> { identity.split_once('|').map(|(_, rest)| rest) }
    fn tp_hint_id(base: &str) -> Option<&str> {
        base.strip_prefix("tp:").map(|rest| rest.split(['|', '@']).next().unwrap_or_default())
    }
    let Some((_, user_agent)) = fingerprint.key.split_once('|') else {
        return false;
    };
    let classic_identity = format!("{user_agent}|{username}|{virtual_id}");
    let tp_identity = format!("{username}|{virtual_id}");

    if let Some(catchup) = hint.strip_prefix("m3u-catchup|") {
        let hint_is_tp = catchup.starts_with("tp:");
        let Some(rest) = without_first_component(catchup) else {
            return false;
        };
        let archive_at = |identity: &str| rest.strip_prefix(identity).is_some_and(|archive| archive.starts_with('|'));
        // A tp hint never matches via the classic identity
        if !hint_is_tp && archive_at(&classic_identity) {
            return true;
        }
        return hint_is_tp
            && archive_at(&tp_identity)
            && match &fingerprint.tp_session_id {
                None => false,
                Some(id) => tp_hint_id(catchup) == Some(id.as_ref()),
            };
    }
    if !is_live_hls_session_token(hint) {
        return false;
    }
    let Some((base, _)) = hint.rsplit_once("|hls|") else {
        return false;
    };
    let Some(hint_identity) = without_first_component(base) else {
        return false;
    };
    if !base.starts_with("tp:") && hint_identity == classic_identity {
        return true;
    }
    base.starts_with("tp:")
        && hint_identity == tp_identity
        && match &fingerprint.tp_session_id {
            None => false,
            Some(id) => tp_hint_id(base) == Some(id.as_ref()),
        }
}

/// Live HLS session token `<base>|hls|<random16>`, as created by `hls_entry_user_session_token`.
pub(super) fn is_live_hls_session_token(token: &str) -> bool {
    token.rsplit_once("|hls|").is_some_and(|(base, suffix)| {
        !base.is_empty() && suffix.len() == 16 && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

/// Entry-route content access for a recreated session: `Some(false)` denied, `None` unknown item.
async fn hls_recreate_content_allowed(
    app_state: &Arc<AppState>,
    user: &ProxyUserCredentials,
    target: &Arc<ConfigTarget>,
    virtual_id: u32,
    is_catchup: bool,
) -> Option<bool> {
    if target.has_output(TargetType::Xtream) {
        if let Ok(item) =
            xtream_get_item_for_stream_id(virtual_id, &app_state.app_config, &app_state.playlists, target, None).await
        {
            let scope = if is_catchup {
                HlsEntryOutputScope::LiveCluster
            } else {
                HlsEntryOutputScope::ItemType(item.item_type)
            };
            return Some(user_allows_entry_content(user, scope, &item));
        }
    }
    if let Ok(item) = m3u_get_item_for_stream_id(virtual_id, &app_state.app_config, &app_state.playlists, target).await
    {
        return Some(user_allows_entry_content(user, HlsEntryOutputScope::ItemType(item.item_type), &item));
    }
    let classified = tuliprox_repository::target_stream_item::classify_virtual_id(
        &app_state.app_config,
        &app_state.playlists,
        target,
        shared::model::VirtualId::new(virtual_id),
    )
    .await;
    if let tuliprox_repository::target_stream_item::ResolvedStreamTarget::Member { ref group, index } = classified {
        // A member VID is not a playlist row: the content filter judges the group's entry, the output scope the
        // member that plays.
        let member_item_type = group.members.get(index).map_or(shared::model::PlaylistItemType::Live, |m| m.item_type);
        let scope =
            if is_catchup { HlsEntryOutputScope::LiveCluster } else { HlsEntryOutputScope::ItemType(member_item_type) };
        if !user_allows_entry_output(user, scope) {
            return Some(false);
        }
        if user.t_filter.is_none() {
            return Some(true);
        }
        let is_allowed = if target.has_output(TargetType::Xtream) {
            let item = tuliprox_repository::target_stream_item::member_to_xtream_item(group, index);
            let group_entry = crate::api::api_utils::failover_group::content_filter_item_for_xtream(
                &classified,
                &item,
                &app_state.app_config,
                &app_state.playlists,
                target,
                None,
            )
            .await;
            group_entry.is_some_and(|entry| user_allows_entry_filter(user, entry.as_ref()))
        } else {
            let item = tuliprox_repository::target_stream_item::member_to_m3u_item(group, index);
            let group_entry = crate::api::api_utils::failover_group::content_filter_item_for_m3u(
                &classified,
                &item,
                &app_state.app_config,
                &app_state.playlists,
                target,
            )
            .await;
            group_entry.is_some_and(|entry| user_allows_entry_filter(user, entry.as_ref()))
        };
        return Some(is_allowed);
    }
    None
}

/// Recreates a missing user session from a sealed `Manifest(Entry)` token.
///
/// With the wrapper the player refreshes only the variant URI, so after a session expiry the
/// token route has to do what an entry refresh did before: identity, access, admission, source,
/// session, fetch. The session keeps the sealed session token and therefore its playback owner.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(super) async fn recreate_hls_session_from_token(
    fingerprint: &Fingerprint,
    req_headers: &HeaderMap,
    app_state: &Arc<AppState>,
    user: &Arc<ProxyUserCredentials>,
    target: &Arc<ConfigTarget>,
    input: &Arc<ConfigInput>,
    virtual_id: u32,
    decoded: &HlsResourceToken,
    is_head: bool,
) -> axum::response::Response {
    let (Some(HlsResourceKind::Manifest(HlsManifestSource::Entry)), Some(hint)) =
        (decoded.kind, decoded.session_token.as_deref())
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let classified = tuliprox_repository::target_stream_item::classify_virtual_id(
        &app_state.app_config,
        &app_state.playlists,
        target,
        shared::model::VirtualId::new(virtual_id),
    )
    .await;
    let hint_matches = hls_session_hint_matches_requester(fingerprint, &user.username, virtual_id, hint)
        || match &classified {
            tuliprox_repository::target_stream_item::ResolvedStreamTarget::Member { group, .. } => {
                hls_session_hint_matches_requester(fingerprint, &user.username, group.group_vid.get(), hint)
            }
            _ => false,
        };
    if hls_cache_enabled_for_user(app_state, target, input, user) || !hint_matches {
        return StatusCode::BAD_REQUEST.into_response();
    }
    // Only an expired session comes back; an evicted, kicked or terminated one stays ended,
    // otherwise two devices over the connection limit would keep evicting each other.
    if app_state.active_users.is_session_ended(hint).await {
        debug_if_enabled!(
            "HLS session recreate refused for ended session {}",
            tuliprox_core::model::session_token_for_log(hint)
        );
        return StatusCode::BAD_REQUEST.into_response();
    }

    match hls_recreate_content_allowed(app_state, user, target, virtual_id, is_m3u_catchup_session_token(hint)).await {
        Some(true) => {}
        allowed => {
            let status = if allowed.is_none() { StatusCode::NOT_FOUND } else { StatusCode::FORBIDDEN };
            return hls_custom_video_manifest_response(
                app_state,
                user,
                CustomVideoStreamType::ChannelUnavailable,
                status,
            )
            .await;
        }
    }

    let archive_reference = resolve_m3u_archive_reference(&decoded.url, Some(hint));
    // Same admission as the entry routes: Activate with strategies and the eviction guard.
    let (connection_admission, _, _) = resolve_playback_request_admission(
        &app_state.admission_ctx(),
        user,
        fingerprint,
        None,
        hint,
        false,
        EvictionReentryGuard::Session(hint),
        false,
        false,
    )
    .await;
    let connection_permission = connection_admission.permission();
    if connection_permission == UserConnectionPermission::Exhausted {
        if connection_admission.is_reentry_suppressed() {
            return crate::api::api_utils::reentry_suppressed_response();
        }
        let stream_channel =
            resolve_stream_channel(app_state, target, input, virtual_id, &decoded.url, archive_reference, Some(hint))
                .await;
        return hls_admission_failure_manifest_response(
            app_state,
            fingerprint,
            user,
            stream_channel,
            input.name.clone(),
            req_headers,
            ConnectFailureReason::UserConnectionsExhausted,
        )
        .await;
    }
    let connection_kind = connection_admission.kind().unwrap_or(crate::api::model::ConnectionKind::Normal);

    let source = match resolve_hls_virtual_source_for_target(app_state, target, virtual_id).await {
        Ok(source) if source.input.id == input.id => source,
        Ok(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Err(status) => return status.into_response(),
    };
    let identity = app_state.active_users.request_identity(&user.username, fingerprint, is_head).await;
    // The lease, and with it the binding tag, can outlive the user session.
    app_state.hls.playlist_handoff.remove_session(hint);
    let original_hls_entry_path = build_virtual_hls_entry_path(target, input, user, virtual_id);
    handle_hls_stream_request(HlsStreamRequest {
        fingerprint,
        app_state,
        user,
        target,
        user_session: None,
        session_token_hint: Some(hint),
        hls_url: &decoded.url,
        archive_reference,
        stream_context: source.stream_context,
        input,
        req_headers,
        connection_permission,
        connection_kind: Some(connection_kind),
        original_hls_entry_path: &original_hls_entry_path,
        stage: HlsRequestStage::Variant {
            source: HlsManifestSource::Entry,
            origin_provider: decoded.origin_provider.as_deref(),
            origin_member_vid: decoded.origin_member_vid,
        },
        entry_identity: Some(&identity),
        is_head,
    })
    .await
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{api::api_utils::tests::group_playback_support::GroupPlaybackEnv, model::TargetOutput};

    #[tokio::test]
    async fn hls_recreate_content_allowed_member_vid_with_filter_hiding_group_entry_returns_false() {
        let env = GroupPlaybackEnv::builder(&["solis", "korath"]).hls().build().await;
        let member_vid = env.group_record.members[0].member_vid.get();

        let mut user = (*env.app_state.app_config.get_user_credentials("viewer").expect("viewer exists")).clone();
        let filter = shared::foundation::get_filter(r#"Group != "General""#, None).expect("valid filter");
        user.t_filter = Some(Arc::new(filter));

        let allowed = hls_recreate_content_allowed(&env.app_state, &user, &env.target, member_vid, false).await;
        assert_eq!(allowed, Some(false));
    }

    #[tokio::test]
    async fn hls_recreate_content_allowed_member_vid_with_filter_allowing_group_entry_returns_true() {
        let env = GroupPlaybackEnv::builder(&["solis", "korath"]).hls().build().await;
        let member_vid = env.group_record.members[0].member_vid.get();

        let mut user = (*env.app_state.app_config.get_user_credentials("viewer").expect("viewer exists")).clone();
        // Group entry has Group="General". Synthesized member row has Group="zdf hd".
        // Filter Group="General" matches group entry but not member row.
        let filter = shared::foundation::get_filter(r#"Group = "General""#, None).expect("valid filter");
        user.t_filter = Some(Arc::new(filter));

        let allowed = hls_recreate_content_allowed(&env.app_state, &user, &env.target, member_vid, false).await;
        assert_eq!(allowed, Some(true));
    }

    #[tokio::test]
    async fn hls_recreate_content_allowed_m3u_member_vid_evaluates_filter_against_group_entry() {
        let env = GroupPlaybackEnv::builder(&["solis", "korath"]).hls().build().await;
        let member_vid = env.group_record.members[0].member_vid.get();

        let mut m3u_target = (*env.target).clone();
        m3u_target.output.retain(|o| matches!(o, TargetOutput::M3u(_)));
        let m3u_target = Arc::new(m3u_target);

        let mut user = (*env.app_state.app_config.get_user_credentials("viewer").expect("viewer exists")).clone();

        // 1. Filter hiding group entry returns Some(false)
        let filter_hide = shared::foundation::get_filter(r#"Group != "General""#, None).expect("valid filter");
        user.t_filter = Some(Arc::new(filter_hide));
        let denied = hls_recreate_content_allowed(&env.app_state, &user, &m3u_target, member_vid, false).await;
        assert_eq!(denied, Some(false));

        // 2. Filter allowing group entry returns Some(true)
        let filter_allow = shared::foundation::get_filter(r#"Group = "General""#, None).expect("valid filter");
        user.t_filter = Some(Arc::new(filter_allow));
        let allowed = hls_recreate_content_allowed(&env.app_state, &user, &m3u_target, member_vid, false).await;
        assert_eq!(allowed, Some(true));
    }
    fn hint_fingerprint(key: &str, ip: &str, addr: &str, tp: Option<&str>) -> Fingerprint {
        let addr: std::net::SocketAddr = addr.parse().unwrap();
        Fingerprint::new(key.to_string(), ip.to_string(), addr).with_tp_session_id(tp.map(std::sync::Arc::from))
    }

    #[test]
    fn classic_sealed_hint_matches_same_user_agent_from_other_ip_only() {
        let hint = "203.0.113.7|agent-a|alice|42|hls|0123456789abcdef";
        let same_ua_other_ip = hint_fingerprint("198.51.100.9|agent-a", "198.51.100.9", "198.51.100.9:5000", None);
        let other_ua = hint_fingerprint("203.0.113.7|agent-b", "203.0.113.7", "203.0.113.7:5000", None);

        assert!(hls_session_hint_matches_requester(&same_ua_other_ip, "alice", 42, hint));
        assert!(!hls_session_hint_matches_requester(&other_ua, "alice", 42, hint));
        assert!(!hls_session_hint_matches_requester(&same_ua_other_ip, "alice", 43, hint));
        assert!(!hls_session_hint_matches_requester(&same_ua_other_ip, "bob", 42, hint));
    }

    #[test]
    fn tp_sealed_hint_matches_only_the_same_header_id() {
        let hint = "tp:start-1|alice|42|hls|0123456789abcdef";
        let same_header_other_identity =
            hint_fingerprint("198.51.100.9|agent-b", "198.51.100.9", "198.51.100.9:6000", Some("start-1"));
        let header_less = hint_fingerprint("203.0.113.7|agent-a", "203.0.113.7", "203.0.113.7:5000", None);
        let other_header = hint_fingerprint("203.0.113.7|agent-a", "203.0.113.7", "203.0.113.7:5000", Some("start-2"));

        assert!(hls_session_hint_matches_requester(&same_header_other_identity, "alice", 42, hint));
        assert!(!hls_session_hint_matches_requester(&header_less, "alice", 42, hint));
        assert!(!hls_session_hint_matches_requester(&other_header, "alice", 42, hint));
        assert!(!hls_session_hint_matches_requester(&header_less, "alice", 43, hint));
        assert!(!hls_session_hint_matches_requester(&header_less, "bob", 42, hint));
    }

    #[test]
    fn tp_hint_never_matches_via_classic_identity() {
        let other_header = hint_fingerprint("203.0.113.7|agent-a", "203.0.113.7", "203.0.113.7:5000", Some("start-2"));
        let live_hint = "tp:start-1|agent-a|alice|42|hls|0123456789abcdef";
        let catchup_hint = "m3u-catchup|tp:start-1|agent-a|alice|42|archive|1";

        assert!(!hls_session_hint_matches_requester(&other_header, "alice", 42, live_hint));
        assert!(!hls_session_hint_matches_requester(&other_header, "alice", 42, catchup_hint));
    }

    #[test]
    fn tp_sealed_hint_never_matches_classic_identity_of_other_user() {
        let hint = "tp:start-1|alice|42|hls|0123456789abcdef";
        let other_user = hint_fingerprint("203.0.113.7|agent-a", "203.0.113.7", "203.0.113.7:5000", Some("start-1"));

        assert!(!hls_session_hint_matches_requester(&other_user, "bob", 42, hint));
    }
}
