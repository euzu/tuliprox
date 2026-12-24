use super::{
    channels::{
        channel_stepped, favourites_page_to_live_page, initial_live_group, show_favourites_group, ChannelAction,
        ChannelList, ChannelStep, Guide, GuideWindow, LiveGroup, Page,
    },
    controls::{action_for_key, KeyGuard, PlayerAction},
    favourites::{use_live_favourites_count, FavouriteButton, WebFavouritesContext},
    media, WebPlayerStage,
};
use crate::{
    app::components::{
        menu_item::MenuItem, music::library::InfiniteScrollTrigger, playlist::EpgGrid, LoadingIndicator, NoContent,
        SplitPane, TextButton,
    },
    hooks::{is_interactive_target, use_key_down},
    i18n::use_translation,
    services::{WebFavouritesService, WebLiveService},
    utils::{get_local_storage_item, set_local_storage_item},
};
use shared::model::{PlayerFavouriteKind, UserLiveChannelDto, UserLiveGroupDto};
use std::rc::Rc;
use yew::{platform::spawn_local, prelude::*};

const GUIDE_KEY: &str = "tp-web-live-guide";
const GUIDE_BEFORE_SECS: i64 = 2 * 3600;
const GUIDE_AFTER_SECS: i64 = 24 * 3600;

/// The time the guide of a group covers. The favourites are listed without programmes.
fn guide_window(shown: bool, group: &LiveGroup) -> Option<GuideWindow> {
    let now = chrono::Utc::now().timestamp();
    (shown && *group != LiveGroup::Favourites).then_some((now - GUIDE_BEFORE_SECS, now + GUIDE_AFTER_SECS))
}

#[derive(Debug, Clone, PartialEq)]
enum Groups {
    Loading,
    Failed,
    Loaded(Rc<Vec<UserLiveGroupDto>>),
}

#[derive(Properties, PartialEq)]
struct GroupMenuProps {
    groups: Rc<Vec<UserLiveGroupDto>>,
    favourites_count: usize,
    open: Option<LiveGroup>,
    on_open: Callback<LiveGroup>,
}

#[component]
fn GroupMenu(props: &GroupMenuProps) -> Html {
    let translate = use_translation();
    let on_open_named = props.on_open.reform(|(name, _): (String, MouseEvent)| LiveGroup::Named(Rc::from(name)));
    let on_open_favourites = props.on_open.reform(|(_, _): (String, MouseEvent)| LiveGroup::Favourites);

    html! {
        <>
            if show_favourites_group(props.favourites_count) {
                <MenuItem
                    key="__favourites__"
                    name="__favourites__"
                    label={translate.t("LABEL.FAVOURITES")}
                    icon="Star"
                    class={if props.open == Some(LiveGroup::Favourites) { "active" } else { "" }}
                    trailing={html! { <span class="tp__web-live__count">{ props.favourites_count }</span> }}
                    onclick={on_open_favourites}
                />
            }
            { for props.groups.iter().map(|group| {
                let active = matches!(&props.open, Some(LiveGroup::Named(name)) if name.as_ref() == group.name.as_str());
                html! {
                    <MenuItem
                        key={group.name.clone()}
                        name={group.name.clone()}
                        label={group.name.clone()}
                        class={if active { "active" } else { "" }}
                        trailing={html! { <span class="tp__web-live__count">{ group.channel_count }</span> }}
                        onclick={on_open_named.clone()}
                    />
                }
            }) }
        </>
    }
}

#[derive(Properties, PartialEq)]
struct ChannelRowProps {
    channel: Rc<UserLiveChannelDto>,
    active: bool,
    on_select: Callback<Rc<UserLiveChannelDto>>,
}

/// A row of its own, so choosing a channel draws two rows and not the whole list.
#[component]
fn ChannelRow(props: &ChannelRowProps) -> Html {
    let channel = &props.channel;
    let onclick = {
        let channel = Rc::clone(channel);
        props.on_select.reform(move |_: (String, MouseEvent)| Rc::clone(&channel))
    };
    let logo = html! {
        <span class="tp__web-live__logo">
            if !channel.logo.is_empty() {
                <img src={channel.logo.clone()} alt="" loading="lazy" decoding="async" />
            }
        </span>
    };
    let number = (channel.channel_no > 0).then_some(channel.channel_no);
    html! {
        <span data-web-channel-id={channel.virtual_id.to_string()} class="tp__web-live__channel-wrap">
            <MenuItem
                name={channel.virtual_id.to_string()}
                label={channel.name.clone()}
                class={classes!("tp__web-live__channel", props.active.then_some("active")).to_string()}
                leading={html! { <><span class="tp__web-live__number">{ number }</span>{ logo }</> }}
                {onclick}
            />
        </span>
    }
}

#[derive(Properties, PartialEq)]
struct ChannelEndProps {
    list: UseReducerHandle<ChannelList>,
}

/// What follows the loaded channels: the next page on its way or its failure.
#[component]
fn ChannelEnd(props: &ChannelEndProps) -> Html {
    let translate = use_translation();
    let onaction = {
        let list = props.list.dispatcher();
        Callback::from(move |()| list.dispatch(ChannelAction::Retry))
    };
    html! {
        <>
            if props.list.failed {
                <NoContent
                    icon="Warn"
                    text={translate.t("MESSAGES.WEB_PLAYER.SERVER")}
                    action_label={translate.t("LABEL.RETRY")}
                    action_icon="Refresh"
                    {onaction}
                />
            }
            <LoadingIndicator loading={props.list.is_loading()} />
        </>
    }
}

#[derive(Properties, PartialEq)]
struct ChannelMenuProps {
    list: UseReducerHandle<ChannelList>,
    playing: Option<u32>,
    on_select: Callback<Rc<UserLiveChannelDto>>,
}

#[component]
fn ChannelMenu(props: &ChannelMenuProps) -> Html {
    let list = &props.list;
    let on_reached = {
        let list = list.dispatcher();
        Callback::from(move |()| list.dispatch(ChannelAction::More))
    };
    html! {
        <>
            { for list.items.iter().map(|channel| html! {
                <ChannelRow
                    key={channel.virtual_id}
                    channel={Rc::clone(channel)}
                    active={props.playing == Some(channel.virtual_id)}
                    on_select={props.on_select.clone()}
                />
            }) }
            if let Some(offset) = list.more() {
                // A new marker for every page: one that stays in view reports nothing.
                <InfiniteScrollTrigger key={offset} {on_reached} />
            }
            <ChannelEnd list={list.clone()} />
        </>
    }
}

#[derive(Properties, PartialEq)]
struct GuidePaneProps {
    guide: Guide,
    list: UseReducerHandle<ChannelList>,
    playing: Option<u32>,
    on_select: Callback<Rc<UserLiveChannelDto>>,
    resize_tick: u64,
}

/// The channels of the group with their programmes. A click on a channel or one of its programmes plays it.
#[component]
fn GuidePane(props: &GuidePaneProps) -> Html {
    let translate = use_translation();
    // The grid gets callbacks that stay the same, so a loaded page draws only its new rows.
    let current = use_mut_ref(|| None::<UseReducerHandle<ChannelList>>);
    *current.borrow_mut() = Some(props.list.clone());
    let on_focus = {
        let current = Rc::clone(&current);
        use_callback(props.on_select.clone(), move |(key, _): (usize, Option<usize>), on_select| {
            let channel = current.borrow().as_ref().and_then(|list| list.items.get(key).cloned());
            if let Some(channel) = channel {
                on_select.emit(channel);
            }
        })
    };
    let on_end = {
        let list = props.list.dispatcher();
        use_callback((), move |(), ()| list.dispatch(ChannelAction::More))
    };
    let list = &props.list;
    if list.items.is_empty() {
        return html! { <ChannelEnd list={list.clone()} /> };
    }
    let active = props.playing.and_then(|id| list.items.iter().position(|channel| channel.virtual_id == id));
    html! {
        <div class="tp__epg tp__web-live__guide" aria-label={translate.t("LABEL.PLAYLIST_EPG")}>
            <EpgGrid
                model={Some(props.guide.model.clone())}
                visible={Rc::clone(&props.guide.visible)}
                can_record={false}
                on_record={Callback::noop()}
                {on_focus}
                {active}
                on_end={Some(on_end)}
                resize_tick={props.resize_tick}
            />
            if list.failed {
                <ChannelEnd list={list.clone()} />
            }
        </div>
    }
}

/// Live TV of the web player: the groups of the target, the channels of one group and a large picture.
#[component]
pub fn WebPlayerLive() -> Html {
    let translate = use_translation();
    let fav_ctx = use_context::<WebFavouritesContext>();
    let live_favourites_count = use_live_favourites_count();
    let service = use_memo((), |()| WebLiveService::new());
    let fav_service = use_memo((), |()| WebFavouritesService::new());
    let groups = use_state(|| Groups::Loading);
    let attempt = use_state(|| 0_u32);
    let list = use_reducer(ChannelList::default);
    let playing = use_state(|| None::<Rc<UserLiveChannelDto>>);
    let guide_shown = use_state(|| get_local_storage_item(GUIDE_KEY).is_some_and(|value| value == "1"));
    let resize_tick = use_state(|| 0_u64);

    {
        let (service, groups, list, fav_ctx) =
            (Rc::clone(&service), groups.setter(), list.dispatcher(), fav_ctx.clone());
        let guide_shown = *guide_shown;
        use_effect_with(*attempt, move |_| {
            groups.set(Groups::Loading);
            spawn_local(async move {
                groups.set(match service.groups().await {
                    Ok(loaded) => {
                        let loaded = loaded.unwrap_or_default();
                        let fav_count = fav_ctx.as_ref().map_or(0, WebFavouritesContext::live_count);
                        if let Some(first) = initial_live_group(fav_count, &loaded) {
                            let window = guide_window(guide_shown, &first);
                            list.dispatch(ChannelAction::Open(first, window));
                        }
                        Groups::Loaded(Rc::new(loaded))
                    }
                    Err(_) => Groups::Failed,
                });
            });
        });
    }
    {
        let (service, fav_service, dispatcher) = (Rc::clone(&service), Rc::clone(&fav_service), list.dispatcher());
        use_effect_with(list.request(), move |request| {
            if let Some(request) = request.clone() {
                spawn_local(async move {
                    let page = match (&request.group, request.window) {
                        (LiveGroup::Favourites, _) => {
                            let page = fav_service.list(Some(PlayerFavouriteKind::Live), request.offset).await;
                            page.map(|page| page.map(favourites_page_to_live_page).map(Page::Channels))
                        }
                        (LiveGroup::Named(name), Some(window)) => {
                            service.guide(name, request.offset, window).await.map(|page| page.map(Page::Guide))
                        }
                        (LiveGroup::Named(name), None) => {
                            service.channels(name, request.offset).await.map(|page| page.map(Page::Channels))
                        }
                    };
                    dispatcher.dispatch(match page {
                        Ok(Some(page)) => ChannelAction::Loaded(request.serial, page),
                        Ok(None) | Err(_) => ChannelAction::Failed(request.serial),
                    });
                });
            }
        });
    }

    let on_open = {
        let list = list.dispatcher();
        use_callback(*guide_shown, move |group: LiveGroup, guide_shown| {
            let window = guide_window(*guide_shown, &group);
            list.dispatch(ChannelAction::Open(group, window));
        })
    };
    let on_guide = {
        let (list, guide_shown) = (list.clone(), guide_shown.clone());
        Callback::from(move |_: String| {
            let shown = !*guide_shown;
            set_local_storage_item(GUIDE_KEY, if shown { "1" } else { "0" });
            guide_shown.set(shown);
            if let Some(group) = list.group.clone() {
                let window = guide_window(shown, &group);
                list.dispatch(ChannelAction::Open(group, window));
            }
        })
    };
    let on_resize = {
        let resize_tick = resize_tick.clone();
        Callback::from(move |_: f64| resize_tick.set(resize_tick.wrapping_add(1)))
    };
    let on_select = {
        let playing = playing.setter();
        use_callback((), move |channel, ()| playing.set(Some(channel)))
    };
    let playing_id = playing.as_ref().map(|channel| channel.virtual_id);
    {
        // Reaches the newest loaded rows whenever the playing channel or the list length changes.
        let (items, current, on_select_key) = (list.items.clone(), playing_id, on_select.clone());
        let list_len = items.len();
        let group_key = list.group.as_ref().map(LiveGroup::key).unwrap_or_default();
        use_key_down((current, list_len, group_key), move |event: &KeyboardEvent| {
            let guard = KeyGuard {
                ctrl: event.ctrl_key(),
                alt: event.alt_key(),
                meta: event.meta_key(),
                default_prevented: event.default_prevented(),
                target_blocked: is_interactive_target(event),
                is_live: true,
                pip_enabled: false,
            };
            let step = match action_for_key(&event.key(), guard) {
                Some(PlayerAction::ChannelUp) => ChannelStep::Up,
                Some(PlayerAction::ChannelDown) => ChannelStep::Down,
                _ => return,
            };
            event.prevent_default();
            if let Some(channel) = channel_stepped(&items, current, step) {
                on_select_key.emit(channel);
            }
        });
    }
    {
        use_effect_with(playing_id, move |channel_id| {
            if let Some(channel_id) = channel_id {
                media::scroll_channel_into_view(*channel_id);
            }
            || ()
        });
    }
    let loaded = match &*groups {
        Groups::Loading => return html! { <LoadingIndicator loading={true} /> },
        Groups::Failed => {
            let onaction = Callback::from(move |()| attempt.set(attempt.wrapping_add(1)));
            return html! {
                <NoContent
                    icon="Warn"
                    text={translate.t("MESSAGES.WEB_PLAYER.SERVER")}
                    action_label={translate.t("LABEL.RETRY")}
                    action_icon="Refresh"
                    {onaction}
                />
            };
        }
        Groups::Loaded(loaded) if loaded.is_empty() => {
            return html! { <NoContent icon="Live" text={translate.t("MESSAGES.WEB_PLAYER.NO_CHANNELS")} /> };
        }
        Groups::Loaded(loaded) => Rc::clone(loaded),
    };

    let on_channel_up = {
        let (items, current, on_select) = (list.items.clone(), playing_id, on_select.clone());
        Callback::from(move |_: String| {
            if let Some(channel) = channel_stepped(&items, current, ChannelStep::Up) {
                on_select.emit(channel);
            }
        })
    };
    let on_channel_down = {
        let (items, current, on_select) = (list.items.clone(), playing_id, on_select.clone());
        Callback::from(move |_: String| {
            if let Some(channel) = channel_stepped(&items, current, ChannelStep::Down) {
                on_select.emit(channel);
            }
        })
    };
    let channel_buttons = html! {
        <>
                <TextButton
                    name="channel-up"
                    icon="ChevronUp"
                    title={translate.t("LABEL.WEB_PLAYER_CHANNEL_UP")}
                    disabled={list.items.is_empty()}
                    onclick={on_channel_up}
                />
                <TextButton
                    name="channel-down"
                    icon="ChevronDown"
                    title={translate.t("LABEL.WEB_PLAYER_CHANNEL_DOWN")}
                    disabled={list.items.is_empty()}
                    onclick={on_channel_down}
                />
        </>
    };
    let picture = match &*playing {
        Some(channel) => html! {
            <>
                <WebPlayerStage virtual_id={channel.virtual_id} tools={channel_buttons} />
                <div class="tp__web-live__title">
                    <h2>{ &channel.name }</h2>
                    <span>{ &channel.group }</span>
                    <FavouriteButton kind={PlayerFavouriteKind::Live} virtual_id={channel.virtual_id} />
                </div>
            </>
        },
        None => html! { <NoContent icon="Live" text={translate.t("MESSAGES.WEB_PLAYER.CHOOSE_CHANNEL")} /> },
    };
    let group_key = list.group.as_ref().map(LiveGroup::key).unwrap_or_default();
    let guide_open = list.guide.is_some();
    let channels = html! {
        <>
            <div class="tp__web-live__tools">
                if list.group != Some(LiveGroup::Favourites) {
                    <TextButton
                        name="guide"
                        icon="Epg"
                        title={translate.t("LABEL.PLAYLIST_EPG")}
                        aria_pressed={Some(guide_shown.to_string())}
                        class={if *guide_shown { "primary" } else { "" }}
                        onclick={on_guide}
                    />
                }
            </div>
            // A new list starts at its top.
            if let Some(guide) = &list.guide {
                <GuidePane key={group_key} guide={guide.clone()} list={list.clone()} playing={playing_id} {on_select}
                    resize_tick={*resize_tick} />
            } else {
                <ChannelMenu key={group_key} list={list.clone()} playing={playing_id} {on_select} />
            }
        </>
    };
    // With programmes the channels need more room; each view remembers its own width.
    let (initial_size, max_size, storage_key) = if guide_open {
        ("48rem", "120rem", "tp-web-live-guide-width")
    } else {
        ("20rem", "36rem", "tp-web-live-channels-width")
    };
    let watching = html! {
        <SplitPane
            class="tp__web-live__watching"
            first_class={classes!("tp__web-live__menu", guide_open.then_some("tp__web-live__menu--guide"))}
            second_class="tp__web-live__picture"
            first={channels}
            second={picture}
            {initial_size}
            min_size="12rem"
            {max_size}
            min_other_size="16rem"
            stack_on_mobile={true}
            {storage_key}
            {on_resize}
        />
    };
    html! {
        <SplitPane
            class="tp__web-live"
            first_class="tp__web-live__menu"
            first={html! {
                <GroupMenu
                    groups={loaded}
                    favourites_count={live_favourites_count}
                    open={list.group.clone()}
                    {on_open}
                />
            }}
            second={watching}
            initial_size="14rem"
            min_size="8rem"
            max_size="24rem"
            stack_on_mobile={true}
            storage_key="tp-web-live-groups-width"
        />
    }
}
