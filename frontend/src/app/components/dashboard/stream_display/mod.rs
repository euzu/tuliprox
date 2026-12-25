mod helpers;
mod item;
mod meter;

use self::{
    helpers::{
        filter_visible_streams, get_adaptive_session_ttl_secs, is_recording_stream, is_stream_metrics_enabled,
        refresh_adaptive_last_seen, update_timestamps, viewer_columns, viewer_columns_template,
        ADAPTIVE_STREAM_CLEANUP_INTERVAL_MILLIS,
    },
    item::{StreamDisplayItem, StreamViewer},
};
use crate::{
    app::{
        components::{
            can_play_preview, menu_item::MenuItem, popup_menu::PopupMenu, NoContent, PlayPreviewDialog, PlayTarget,
            PLAY_PERMISSION,
        },
        ConfigContext,
    },
    hooks::{use_clipboard_copy, use_service_context},
    i18n::use_translation,
    model::EventMessage,
};
use gloo_timers::callback::Interval;
pub use helpers::get_stream_info_config;
pub(super) use helpers::is_background_transfer_stream;
use shared::{
    defaults::default_kick_secs,
    model::{
        Permission, PlaylistItemType, PlaylistRequest, PlaylistUrlResolveRequest, ProtocolMessage, StreamInfo,
        StreamInfoConfigDto, StreamInfoFieldsSet, UserCommand, VirtualId,
    },
};
use std::{cell::Cell, collections::HashMap, rc::Rc, str::FromStr, sync::Arc};
use yew::{platform::spawn_local, prelude::*};

/// What the viewers of one shared stream have in common.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum SharedStreamKey {
    Id(u64),
    /// Without metrics a failover group is keyed by target and group, not the active member URL.
    FailoverGroup {
        target_id: u16,
        group_virtual_id: u32,
    },
    /// Without stream metrics every shared stream has the id 0, the address tells them apart.
    Url(Arc<str>),
}

impl SharedStreamKey {
    fn of(stream: &StreamInfo) -> Option<Self> {
        let channel = &stream.channel;
        if !channel.shared {
            return None;
        }
        if let Some(id) = channel.shared_stream_id.filter(|&id| id != 0) {
            return Some(Self::Id(id));
        }
        if let Some(group_virtual_id) = channel.group_virtual_id {
            return Some(Self::FailoverGroup { target_id: channel.target_id, group_virtual_id });
        }
        (!channel.url.is_empty()).then(|| Self::Url(Arc::clone(&channel.url)))
    }
}

/// Puts the viewers of one shared stream together, at the place of the first one.
/// Every other stream is a group of its own.
fn group_shared_streams(streams: &[Rc<StreamInfo>]) -> Vec<Vec<Rc<StreamInfo>>> {
    let mut groups: Vec<Vec<Rc<StreamInfo>>> = Vec::with_capacity(streams.len());
    let mut places: HashMap<SharedStreamKey, usize> = HashMap::new();
    for stream in streams {
        if let Some(key) = SharedStreamKey::of(stream) {
            if let Some(&place) = places.get(&key) {
                groups[place].push(Rc::clone(stream));
                continue;
            }
            places.insert(key, groups.len());
        }
        groups.push(vec![Rc::clone(stream)]);
    }
    groups
}

/// The key of a row. A shared stream keeps its row while viewers come and go.
fn stream_group_key(group: &[Rc<StreamInfo>]) -> String {
    let Some(stream) = group.first() else { return String::new() };
    match SharedStreamKey::of(stream) {
        Some(SharedStreamKey::Id(id)) => format!("shared-{id}"),
        Some(SharedStreamKey::FailoverGroup { target_id, group_virtual_id }) => {
            format!("shared-group-{target_id}-{group_virtual_id}")
        }
        Some(SharedStreamKey::Url(url)) => format!("shared-{url}"),
        None => stream_display_key(stream),
    }
}

fn stream_display_key(stream: &StreamInfo) -> String {
    // Prefer a stable session identity so archive HLS segment addr/uid churn does not remount the row.
    if let Some(token) = stream.session_token.as_deref().filter(|token| !token.is_empty()) {
        return format!("session-{token}-{}-{}", stream.addr, stream.uid);
    }
    if stream.channel.item_type == PlaylistItemType::Catchup {
        return format!("catchup-{}-{}-{}-{}", stream.username, stream.channel.virtual_id, stream.addr, stream.uid);
    }
    format!("{}-{}", stream.addr, stream.uid)
}

#[derive(Properties, PartialEq, Clone)]
pub struct StreamDisplayProps {
    pub streams: Option<Vec<Rc<StreamInfo>>>,
    pub stream_info_config: Option<Rc<StreamInfoConfigDto>>,
}

fn build_user_comments<I>(credentials: I) -> HashMap<String, Option<String>>
where
    I: IntoIterator<Item = (String, Option<String>)>,
{
    let mut comments = HashMap::<String, Option<String>>::new();

    for (username, comment) in credentials {
        let normalized = comment.and_then(|s| {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        });

        match comments.get(&username) {
            None => {
                comments.insert(username, normalized);
            }
            Some(None) if normalized.is_some() => {
                comments.insert(username, normalized);
            }
            Some(Some(_) | None) => {}
        }
    }

    comments
}

pub(crate) fn failover_members_effect_deps(
    selected_dto: Option<&Rc<StreamInfo>>,
    popup_is_open: bool,
) -> (Option<u32>, bool) {
    (selected_dto.map(|d| d.uid), popup_is_open)
}

/// The entry of a stream card to preview, when the account may ask for its
/// address and the entry can be played. A recording or background transfer
/// is not a playlist entry to open.
pub(crate) fn stream_play_target(stream: &StreamInfo, has_permission: bool) -> Option<PlayTarget> {
    let target = PlayTarget::for_stream(stream)?;
    (can_play_preview(has_permission, Some(&target))
        && !is_recording_stream(stream)
        && !is_background_transfer_stream(stream))
    .then_some(target)
}

pub fn is_eligible_for_failover_switch(stream: &StreamInfo) -> bool {
    stream.channel.item_type == PlaylistItemType::Live
        && !is_background_transfer_stream(stream)
        && !is_recording_stream(stream)
        && (stream.channel.group_virtual_id.is_some() || stream.member_info.is_some())
}

#[component]
pub fn StreamDisplay(props: &StreamDisplayProps) -> Html {
    let translate = use_translation();
    let service_ctx = use_service_context();
    let can_switch = service_ctx.auth.has_permission(Permission::SystemWrite);
    let can_play = service_ctx.auth.has_permission(PLAY_PERMISSION);
    let copy_to_clipboard = use_clipboard_copy();
    let config_ctx = use_context::<ConfigContext>().expect("Config context not found");
    let popup_anchor_ref = use_state(|| None::<web_sys::Element>);
    let popup_is_open = use_state(|| false);
    let switch_anchor_ref = use_state(|| None::<web_sys::Element>);
    let switch_popup_is_open = use_state(|| false);
    let selected_dto = use_state(|| None::<Rc<StreamInfo>>);
    let play_target = use_state(|| None::<PlayTarget>);
    let failover_members = use_state(|| None::<shared::model::StreamFailoverMembersDto>);
    let failover_members_loaded = use_state(|| false);
    let adaptive_last_seen = use_state(HashMap::<u32, u64>::new);
    let cleanup_now_secs = use_state(shared::utils::current_time_secs);
    let adaptive_session_ttl_secs = get_adaptive_session_ttl_secs(&config_ctx);
    let metrics_enabled = is_stream_metrics_enabled(&config_ctx);
    let user_comments = use_memo(config_ctx.api_proxy.clone(), |api_proxy| {
        api_proxy.as_ref().map_or_else(HashMap::new, |api_proxy| {
            build_user_comments(api_proxy.user.iter().flat_map(|target_user| {
                target_user
                    .credentials
                    .iter()
                    .map(|credential| (credential.username.clone(), credential.comment.clone()))
            }))
        })
    });

    use_effect_with((), move |()| {
        let interval = Interval::new(1000, update_timestamps);
        move || drop(interval)
    });

    {
        let adaptive_last_seen = adaptive_last_seen.clone();
        let streams = props.streams.clone();
        use_effect_with(streams, move |streams| {
            refresh_adaptive_last_seen(&adaptive_last_seen, streams);
            || ()
        });
    }

    {
        let cleanup_now_secs = cleanup_now_secs.clone();
        use_effect_with((), move |()| {
            let interval = Interval::new(ADAPTIVE_STREAM_CLEANUP_INTERVAL_MILLIS, move || {
                cleanup_now_secs.set(shared::utils::current_time_secs());
            });
            move || drop(interval)
        });
    }

    {
        let websocket = service_ctx.websocket.clone();
        let event_service = service_ctx.event.clone();
        use_effect_with(metrics_enabled, move |metrics_enabled| {
            let subid = if *metrics_enabled {
                websocket.send_message(ProtocolMessage::StreamMeterSubscribe);
                let websocket_for_events = websocket.clone();
                Some(event_service.subscribe(move |msg| {
                    if let EventMessage::WebSocketStatus(true) = msg {
                        websocket_for_events.send_message(ProtocolMessage::StreamMeterSubscribe);
                    }
                }))
            } else {
                None
            };

            move || {
                if let Some(subid) = subid {
                    event_service.unsubscribe(subid);
                    websocket.send_message(ProtocolMessage::StreamMeterUnsubscribe);
                }
            }
        });
    }

    let visible_streams = use_memo(
        (props.streams.clone(), (*adaptive_last_seen).clone(), *cleanup_now_secs, adaptive_session_ttl_secs),
        |(streams, adaptive_last_seen, cleanup_now_secs, adaptive_session_ttl_secs)| {
            filter_visible_streams(streams.clone(), adaptive_last_seen, *cleanup_now_secs, *adaptive_session_ttl_secs)
        },
    );

    {
        let popup_is_open = popup_is_open.clone();
        let popup_anchor_ref = popup_anchor_ref.clone();
        let switch_popup_is_open = switch_popup_is_open.clone();
        let switch_anchor_ref = switch_anchor_ref.clone();
        let failover_members = failover_members.clone();
        let failover_members_loaded = failover_members_loaded.clone();
        let selected_dto = selected_dto.clone();
        let visible_streams_dep = (*visible_streams).clone();
        use_effect_with(
            (visible_streams_dep, (*selected_dto).as_ref().map(|stream| stream.uid)),
            move |(visible_streams, selected_uid)| {
                let selected_uid = *selected_uid;
                let is_selected_visible = selected_uid.is_none_or(|uid| {
                    visible_streams.as_ref().is_some_and(|streams| streams.iter().any(|stream| stream.uid == uid))
                });

                if !is_selected_visible {
                    popup_is_open.set(false);
                    popup_anchor_ref.set(None);
                    switch_popup_is_open.set(false);
                    switch_anchor_ref.set(None);
                    failover_members.set(None);
                    failover_members_loaded.set(false);
                    selected_dto.set(None);
                }

                || ()
            },
        );
    }

    {
        let selected_dto = selected_dto.clone();
        let failover_members = failover_members.clone();
        let failover_members_loaded = failover_members_loaded.clone();
        let streams_service = service_ctx.streams.clone();
        use_effect_with(
            failover_members_effect_deps(selected_dto.as_ref(), *switch_popup_is_open),
            move |(stream_id_opt, is_open)| {
                // Set when another stream is chosen or the menu closes: the answer would list the wrong members.
                let outdated = Rc::new(Cell::new(false));
                if *is_open {
                    if can_switch {
                        if let Some(stream_id) = *stream_id_opt {
                            if selected_dto.as_ref().is_some_and(|dto| is_eligible_for_failover_switch(dto)) {
                                let failover_members = failover_members.clone();
                                let failover_members_loaded = failover_members_loaded.clone();
                                let outdated = Rc::clone(&outdated);
                                let streams_service = streams_service.clone();
                                spawn_local(async move {
                                    let members = streams_service.get_failover_members(stream_id).await.ok().flatten();
                                    if !outdated.get() {
                                        failover_members.set(members);
                                        failover_members_loaded.set(true);
                                    }
                                });
                            } else {
                                failover_members.set(None);
                                failover_members_loaded.set(true);
                            }
                        } else {
                            failover_members.set(None);
                            failover_members_loaded.set(true);
                        }
                    } else {
                        failover_members.set(None);
                        failover_members_loaded.set(true);
                    }
                }
                move || outdated.set(true)
            },
        );
    }

    let handle_play_click = {
        let play_target = play_target.clone();
        Callback::from(move |dto: Rc<StreamInfo>| {
            if let Some(target) = stream_play_target(&dto, can_play) {
                play_target.set(Some(target));
            }
        })
    };

    let handle_play_close = {
        let play_target = play_target.clone();
        Callback::from(move |()| play_target.set(None))
    };

    let handle_popup_close = {
        let set_is_open = popup_is_open.clone();
        Callback::from(move |()| {
            set_is_open.set(false);
        })
    };

    let handle_switch_popup_close = {
        let set_is_open = switch_popup_is_open.clone();
        let set_failover_members = failover_members.clone();
        let set_loaded = failover_members_loaded.clone();
        Callback::from(move |()| {
            set_is_open.set(false);
            set_failover_members.set(None);
            set_loaded.set(false);
        })
    };

    let handle_popup_onclick = {
        let set_selected_dto = selected_dto.clone();
        let set_anchor_ref = popup_anchor_ref.clone();
        let set_is_open = popup_is_open.clone();
        let close_switch = handle_switch_popup_close.clone();
        use_callback((), move |(dto, event): (Rc<StreamInfo>, MouseEvent), ()| {
            if let Some(streams) = event.target_dyn_into::<web_sys::Element>() {
                // Both menus act on the selected stream; the keyboard opens one without closing the other.
                close_switch.emit(());
                set_selected_dto.set(Some(dto));
                set_anchor_ref.set(Some(streams));
                set_is_open.set(true);
            }
        })
    };

    let handle_switch_click = {
        let set_selected_dto = selected_dto.clone();
        let set_anchor_ref = switch_anchor_ref.clone();
        let set_is_open = switch_popup_is_open.clone();
        let set_failover_members = failover_members.clone();
        let set_loaded = failover_members_loaded.clone();
        let close_actions = handle_popup_close.clone();
        let close_switch = handle_switch_popup_close.clone();
        let open_uid = selected_dto.as_ref().filter(|_| *switch_popup_is_open).map(|stream| stream.uid);
        Callback::from(move |(dto, node_ref): (Rc<StreamInfo>, NodeRef)| {
            if open_uid == Some(dto.uid) {
                close_switch.emit(());
                return;
            }
            if let Some(element) = node_ref.cast::<web_sys::Element>() {
                close_actions.emit(());
                set_selected_dto.set(Some(dto));
                set_failover_members.set(None);
                set_loaded.set(false);
                set_anchor_ref.set(Some(element));
                set_is_open.set(true);
            }
        })
    };

    let handle_menu_click = {
        let popup_is_open_state = popup_is_open.clone();
        let switch_popup_is_open_state = switch_popup_is_open.clone();
        let failover_members_state = failover_members.clone();
        let failover_members_loaded_state = failover_members_loaded.clone();
        let translate = translate.clone();
        let services = service_ctx.clone();
        let selected_dto = selected_dto.clone();
        let copy_to_clipboard = copy_to_clipboard.clone();
        let kick_secs = config_ctx
            .config
            .as_ref()
            .and_then(|app_cfg| app_cfg.config.web_ui.as_ref())
            .map_or_else(default_kick_secs, |web_ui| web_ui.kick_secs);
        Callback::from(move |(name, _): (String, _)| {
            if let Some(member_vid_str) = name.strip_prefix("switch_member:") {
                if services.auth.has_permission(Permission::SystemWrite) {
                    if let Ok(member_vid) = member_vid_str.parse::<u32>() {
                        if let Some(dto) = (*selected_dto).as_ref() {
                            let stream_id = dto.uid;
                            let services = services.clone();
                            let translate = translate.clone();
                            spawn_local(async move {
                                if services.streams.switch_failover_member(stream_id, member_vid).await.unwrap_or(false)
                                {
                                    services.toastr.success(translate.t("MESSAGES.SWITCH_FAILOVER_MEMBER_SUCCESS"));
                                } else {
                                    services.toastr.error(translate.t("MESSAGES.SWITCH_FAILOVER_MEMBER_FAILED"));
                                }
                            });
                        }
                    }
                }
                switch_popup_is_open_state.set(false);
                failover_members_state.set(None);
                failover_members_loaded_state.set(false);
                return;
            }
            if let Ok(action) = StreamDisplayAction::from_str(&name) {
                if let Some(dto) = (*selected_dto).as_ref() {
                    if is_background_transfer_stream(dto) || is_recording_stream(dto) {
                        popup_is_open_state.set(false);
                        return;
                    }
                }
                match action {
                    StreamDisplayAction::Kick => {
                        if let Some(dto) = (*selected_dto).as_ref() {
                            if !services.websocket.send_message(ProtocolMessage::UserAction(UserCommand::Kick(
                                dto.addr,
                                VirtualId::new(dto.channel.virtual_id),
                                kick_secs,
                            ))) {
                                services.toastr.error(translate.t("MESSAGES.FAILED_TO_KICK_USER_STREAM"));
                            }
                        }
                    }
                    StreamDisplayAction::CopyLinkTuliproxVirtualId => {
                        if let Some(dto) = &*selected_dto {
                            copy_to_clipboard.emit(dto.channel.virtual_id.to_string());
                        }
                    }
                    StreamDisplayAction::CopyLinkProviderUrl => {
                        if let Some(dto) = &*selected_dto {
                            if is_background_transfer_stream(dto) {
                                popup_is_open_state.set(false);
                                return;
                            }
                            let url = dto.channel.url.to_string();
                            let playlist_request = PlaylistRequest::Target(dto.channel.target_id);
                            let copy_to_clipboard = copy_to_clipboard.clone();
                            let services = services.clone();
                            let translate = translate.clone();
                            spawn_local(async move {
                                let request = PlaylistUrlResolveRequest::Provider { playlist_request, url };
                                if let Some(resolved) = services.playlist.resolve_url(request).await {
                                    copy_to_clipboard.emit(resolved);
                                } else {
                                    services.toastr.error(translate.t("MESSAGES.FAILED_TO_RETRIEVE_PROVIDER_URL"));
                                }
                            });
                        }
                    }
                    StreamDisplayAction::CopyLinkTuliproxWebPlayerUrl => {
                        if let Some(dto) = &*selected_dto {
                            if is_background_transfer_stream(dto) {
                                popup_is_open_state.set(false);
                                return;
                            }
                            let target_id = dto.channel.target_id;
                            let virtual_id = dto.channel.virtual_id;
                            let cluster = dto.channel.cluster;
                            let services = services.clone();
                            let translate = translate.clone();
                            let copy_to_clipboard = copy_to_clipboard.clone();
                            spawn_local(async move {
                                let request = PlaylistUrlResolveRequest::Webplayer { target_id, virtual_id, cluster };
                                if let Some(url) = services.playlist.resolve_url(request).await {
                                    copy_to_clipboard.emit(url);
                                } else {
                                    services.toastr.error(translate.t("MESSAGES.FAILED_TO_RETRIEVE_WEBPLAYER_URL"));
                                }
                            });
                        }
                    }
                }
            }
            popup_is_open_state.set(false);
        })
    };

    let hide_flags = props.stream_info_config.as_ref().map_or_else(StreamInfoFieldsSet::new, |cfg| cfg.get_flags());
    let viewer_template = viewer_columns_template(&viewer_columns(hide_flags, metrics_enabled));

    html! {
        <div class="tp__stream-display">
            <div class="tp__stream-display__header">
                <label>{translate.t("LABEL.ACTIVE_STREAMS")}</label>
            </div>
            <div class="tp__stream-display__body">
            {
                if let Some(streams) = visible_streams.as_ref() {
                    if streams.is_empty() {
                        html! { <NoContent text={translate.t("LABEL.NO_ACTIVE_STREAMS")} /> }
                    } else {
                        html! {
                            <>
                                <div class="tp__stream-display__list" style={format!("--tp-viewer-columns:{viewer_template};")}>
                                    { for group_shared_streams(streams).into_iter().filter_map(|group| {
                                        let key = stream_group_key(&group);
                                        let comment = |stream: &StreamInfo| {
                                            user_comments.get(stream.username.as_str()).cloned().flatten()
                                        };
                                        // A recording has no menu and no user, so a viewer stands for the group.
                                        let stream = group
                                            .iter()
                                            .find(|stream| !is_recording_stream(stream))
                                            .or_else(|| group.first())
                                            .map(Rc::clone)?;
                                        let viewers: Vec<StreamViewer> = group
                                            .into_iter()
                                            .map(|stream| StreamViewer { user_comment: comment(&stream), stream })
                                            .collect();
                                        let show_switch_source =
                                            can_switch && is_eligible_for_failover_switch(&stream);
                                        let show_play = stream_play_target(&stream, can_play).is_some();
                                        Some(html! {
                                            <StreamDisplayItem
                                                key={key}
                                                stream={stream}
                                                metrics_enabled={metrics_enabled}
                                                stream_info={props.stream_info_config.clone()}
                                                on_popup_click={handle_popup_onclick.clone()}
                                                viewers={viewers}
                                                show_switch_source={show_switch_source}
                                                on_switch_click={handle_switch_click.clone()}
                                                show_play={show_play}
                                                on_play_click={handle_play_click.clone()}
                                            />
                                        })
                                    })}
                                </div>
                                <PopupMenu is_open={*popup_is_open} anchor_ref={(*popup_anchor_ref).clone()} on_close={handle_popup_close}>
                                    <MenuItem icon="Disconnect" name={StreamDisplayAction::Kick.to_string()} label={translate.t("LABEL.KICK")} onclick={&handle_menu_click} class="tp__delete_action"></MenuItem>
                                    <MenuItem icon="Clipboard" name={StreamDisplayAction::CopyLinkTuliproxVirtualId.to_string()} label={translate.t("LABEL.COPY_LINK_TULIPROX_VIRTUAL_ID")} onclick={&handle_menu_click}></MenuItem>
                                    <MenuItem icon="Clipboard" name={StreamDisplayAction::CopyLinkTuliproxWebPlayerUrl.to_string()} label={translate.t("LABEL.COPY_LINK_TULIPROX_WEBPLAYER_URL")} onclick={&handle_menu_click}></MenuItem>
                                    <MenuItem icon="Clipboard" name={StreamDisplayAction::CopyLinkProviderUrl.to_string()} label={translate.t("LABEL.COPY_LINK_PROVIDER_URL")} onclick={&handle_menu_click}></MenuItem>
                                </PopupMenu>
                                <PopupMenu is_open={*switch_popup_is_open} anchor_ref={(*switch_anchor_ref).clone()} on_close={handle_switch_popup_close}>
                                    <div class="tp__stream-display__menu-header">
                                        {translate.t("LABEL.SWITCH_SOURCE")}
                                    </div>
                                    {
                                        if let Some(members_dto) = failover_members.as_ref() {
                                            if members_dto.members.is_empty() {
                                                html! { <div class="tp__stream-display__menu-note">{translate.t("MESSAGES.SWITCH_FAILOVER_MEMBER_FAILED")}</div> }
                                            } else {
                                                html! { <>{ for members_dto.members.iter().filter_map(|member| {
                                                    let vid = member.member_vid?.get();
                                                    let is_active = members_dto.current_member_vid == Some(vid);
                                                    let icon = if is_active { "CheckMark" } else { "ArrowRight" };
                                                    let label = format!("{} ({})", member.title, member.input_name);
                                                    let action_name = format!("switch_member:{vid}");
                                                    let class = if is_active { "active" } else { "" };
                                                    Some(html! {
                                                        <MenuItem
                                                            key={vid}
                                                            icon={icon}
                                                            name={action_name}
                                                            label={label}
                                                            class={class}
                                                            onclick={&handle_menu_click}
                                                        />
                                                    })
                                                })}</>}
                                            }
                                        } else if *failover_members_loaded {
                                            html! { <div class="tp__stream-display__menu-note">{translate.t("MESSAGES.SWITCH_FAILOVER_MEMBER_FAILED")}</div> }
                                        } else {
                                            html! {}
                                        }
                                    }
                                </PopupMenu>
                                {
                                    if let Some(target) = (*play_target).as_ref() {
                                        html! { <PlayPreviewDialog target={target.clone()} on_close={handle_play_close.clone()} /> }
                                    } else {
                                        Html::default()
                                    }
                                }
                            </>
                        }
                    }
                } else {
                    html! { <NoContent text={translate.t("LABEL.NO_ACTIVE_STREAMS")} /> }
                }
            }
           </div>
        </div>
    }
}

#[derive(Debug, Clone, Eq, PartialEq, strum_macros::Display, strum_macros::EnumString)]
#[strum(serialize_all = "snake_case")]
enum StreamDisplayAction {
    Kick,
    CopyLinkTuliproxVirtualId,
    CopyLinkTuliproxWebPlayerUrl,
    CopyLinkProviderUrl,
}

#[cfg(test)]
mod tests {
    use super::{build_user_comments, group_shared_streams, stream_display_key, stream_group_key};
    use shared::{
        model::{PlaylistItemType, StreamChannel, StreamInfo, XtreamCluster},
        utils::Internable,
    };
    use std::{
        collections::HashMap,
        net::{IpAddr, Ipv4Addr, SocketAddr},
        rc::Rc,
    };

    fn test_stream(uid: u32, session_token: Option<&str>, item_type: PlaylistItemType) -> StreamInfo {
        StreamInfo {
            uid,
            meter_uid: 0,
            username: "user".to_string(),
            channel: StreamChannel {
                target_id: 1,
                virtual_id: 42,
                group_virtual_id: None,
                provider_id: 1,
                item_type,
                cluster: XtreamCluster::Live,
                group: "group".intern(),
                title: "title".intern(),
                url: "http://example.com/live.ts".intern(),
                input_name: "input".intern(),
                shared: false,
                shared_joined_existing: None,
                shared_stream_id: None,
                technical: None,
                epg_channel_id: None,
                epg_reference_ts: None,
                upstream_user_agent: None,
            },
            provider: "provider".intern(),
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080 + u16::try_from(uid).unwrap_or(0)),
            client_ip: "127.0.0.1".to_string(),
            user_agent: String::new(),
            ts: 0,
            started_at: 0,
            country_code: None,
            session_token: session_token.map(str::to_string),
            preserved: false,
            previous_session_id: None,
            member_info: None,
        }
    }

    #[test]
    fn test_build_user_comments_prefers_first_non_none_comment() {
        let comments = build_user_comments([
            ("alice".to_string(), None),
            ("alice".to_string(), Some("first".to_string())),
            ("alice".to_string(), Some("second".to_string())),
            ("bob".to_string(), Some("kept".to_string())),
        ]);

        assert_eq!(comments.get("alice"), Some(&Some("first".to_string())));
        assert_eq!(comments.get("bob"), Some(&Some("kept".to_string())));
    }

    #[test]
    fn test_build_user_comments_keeps_existing_some_comment() {
        let comments =
            build_user_comments([("alice".to_string(), Some("first".to_string())), ("alice".to_string(), None)]);

        assert_eq!(comments, HashMap::from([("alice".to_string(), Some("first".to_string()))]));
    }

    #[test]
    fn test_stream_display_key_disambiguates_visible_duplicate_sessions() {
        let first = test_stream(1, Some("tok"), PlaylistItemType::LiveHls);
        let second = test_stream(2, Some("tok"), PlaylistItemType::LiveHls);

        assert_ne!(stream_display_key(&first), stream_display_key(&second));

        let first = test_stream(1, None, PlaylistItemType::Catchup);
        let second = test_stream(2, None, PlaylistItemType::Catchup);

        assert_ne!(stream_display_key(&first), stream_display_key(&second));
    }

    #[test]
    fn play_target_only_for_playable_entries_with_the_permission() {
        let live = test_stream(1, None, PlaylistItemType::Live);
        assert!(super::stream_play_target(&live, true).is_some());
        assert!(
            super::stream_play_target(&live, false).is_none(),
            "the resolve route needs the playlist read permission"
        );

        let dash = test_stream(2, None, PlaylistItemType::LiveDash);
        assert!(super::stream_play_target(&dash, true).is_none());

        let catchup = test_stream(3, None, PlaylistItemType::Catchup);
        assert!(super::stream_play_target(&catchup, true).is_none());

        let mut recording = test_stream(4, None, PlaylistItemType::Live);
        recording.user_agent = shared::model::RECORDING_STREAM_USER_AGENT.to_string();
        assert!(super::stream_play_target(&recording, true).is_none());

        let mut transfer = test_stream(5, None, PlaylistItemType::Live);
        transfer.client_ip = crate::model::BACKGROUND_TRANSFER_CLIENT_IP.to_string();
        transfer.provider = crate::model::BACKGROUND_TRANSFER_PROVIDER.intern();
        assert!(super::stream_play_target(&transfer, true).is_none());
    }

    #[test]
    fn test_is_eligible_for_failover_switch() {
        // Live MPEG-TS group stream is eligible
        let mut group_ts = test_stream(1, None, PlaylistItemType::Live);
        group_ts.channel.group_virtual_id = Some(10);
        assert!(super::is_eligible_for_failover_switch(&group_ts));

        // Non-group stream is not eligible
        let non_group_ts = test_stream(2, None, PlaylistItemType::Live);
        assert!(!super::is_eligible_for_failover_switch(&non_group_ts));

        // Live HLS group stream is not eligible (no runtime switcher)
        let mut group_hls = test_stream(3, None, PlaylistItemType::LiveHls);
        group_hls.channel.group_virtual_id = Some(10);
        assert!(!super::is_eligible_for_failover_switch(&group_hls));

        // Catchup group stream is not eligible
        let mut group_catchup = test_stream(4, None, PlaylistItemType::Catchup);
        group_catchup.channel.group_virtual_id = Some(10);
        assert!(!super::is_eligible_for_failover_switch(&group_catchup));

        // Recording stream is not eligible
        let mut recording = test_stream(5, None, PlaylistItemType::Live);
        recording.channel.group_virtual_id = Some(10);
        recording.user_agent = shared::model::RECORDING_STREAM_USER_AGENT.to_string();
        assert!(!super::is_eligible_for_failover_switch(&recording));

        // Live MPEG-TS stream with member_info is eligible even without group_virtual_id
        let mut member_info_ts = test_stream(6, None, PlaylistItemType::Live);
        member_info_ts.channel.group_virtual_id = None;
        member_info_ts.member_info = Some(shared::model::StreamMemberInfo {
            title: std::sync::Arc::from("Title"),
            input_name: std::sync::Arc::from("input-1"),
            provider: std::sync::Arc::from("prov-1"),
            member_vid: Some(42),
        });
        assert!(super::is_eligible_for_failover_switch(&member_info_ts));
    }

    #[test]
    fn test_failover_members_effect_deps_change_on_reopen_same_stream() {
        let stream = Rc::new(test_stream(42, None, PlaylistItemType::Live));
        let open_first = super::failover_members_effect_deps(Some(&stream), true);
        let closed = super::failover_members_effect_deps(Some(&stream), false);
        let open_second = super::failover_members_effect_deps(Some(&stream), true);

        assert_eq!(open_first, (Some(42), true));
        assert_eq!(closed, (Some(42), false));
        assert_eq!(open_second, (Some(42), true));
        assert_ne!(closed, open_second, "Reopening the same stream must trigger the effect");
    }

    #[test]
    fn viewers_of_one_shared_stream_share_a_row_at_the_place_of_the_first() {
        let stream = |uid: u32, shared: Option<u64>, url: &str| {
            let mut stream = test_stream(uid, None, PlaylistItemType::Live);
            stream.channel.shared = shared.is_some();
            stream.channel.shared_stream_id = shared;
            stream.channel.url = url.intern();
            Rc::new(stream)
        };
        let uids = |streams: &[Rc<StreamInfo>]| -> Vec<Vec<u32>> {
            group_shared_streams(streams).iter().map(|group| group.iter().map(|stream| stream.uid).collect()).collect()
        };

        let streams = [
            stream(1, Some(7), "a"),
            stream(2, None, "a"),
            stream(3, Some(8), "a"),
            stream(4, Some(7), "b"),
            stream(5, None, "a"),
        ];
        assert_eq!(uids(&streams), [vec![1, 4], vec![2], vec![3], vec![5]]);
        assert_eq!(stream_group_key(&streams[..1]), stream_group_key(&streams[3..4]));
        assert_ne!(stream_group_key(&streams[1..2]), stream_group_key(&streams[4..]));

        // Without metrics the id is 0 for every shared stream.
        let streams = [stream(1, Some(0), "a"), stream(2, Some(0), "b"), stream(3, Some(0), "a")];
        assert_eq!(uids(&streams), [vec![1, 3], vec![2]]);
    }

    #[test]
    fn failover_groups_with_same_member_stay_separate_rows_without_metrics() {
        let group_stream = |uid: u32, target_id: u16, group_vid: Option<u32>, url: &str| {
            let mut stream = test_stream(uid, None, PlaylistItemType::Live);
            stream.channel.target_id = target_id;
            stream.channel.group_virtual_id = group_vid;
            stream.channel.shared = true;
            stream.channel.shared_stream_id = Some(0);
            stream.channel.url = url.intern();
            Rc::new(stream)
        };
        let uids = |streams: &[Rc<StreamInfo>]| -> Vec<Vec<u32>> {
            group_shared_streams(streams).iter().map(|group| group.iter().map(|stream| stream.uid).collect()).collect()
        };

        let streams = [
            group_stream(1, 1, Some(100), "http://example.com/member-a.ts"),
            group_stream(2, 1, Some(101), "http://example.com/member-a.ts"),
            group_stream(3, 2, Some(100), "http://example.com/member-a.ts"),
            group_stream(4, 1, None, "http://example.com/member-a.ts"),
            group_stream(5, 1, Some(100), "http://example.com/member-b.ts"),
        ];

        assert_eq!(uids(&streams), [vec![1, 5], vec![2], vec![3], vec![4]]);
        assert_eq!(stream_group_key(&streams[0..1]), stream_group_key(&streams[4..5]));
        assert_ne!(stream_group_key(&streams[0..1]), stream_group_key(&streams[1..2]));
        assert_ne!(stream_group_key(&streams[0..1]), stream_group_key(&streams[2..3]));
        assert_ne!(stream_group_key(&streams[0..1]), stream_group_key(&streams[3..4]));
    }
}
