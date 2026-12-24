use super::{
    channels::{ChannelAction, ChannelList, Guide, GuideWindow, Page},
    WebPlayerStage,
};
use crate::{
    app::components::{
        menu_item::MenuItem, music::library::InfiniteScrollTrigger, playlist::EpgGrid, LoadingIndicator, NoContent,
        SplitPane, TextButton,
    },
    i18n::use_translation,
    services::WebLiveService,
    utils::{get_local_storage_item, set_local_storage_item},
};
use shared::model::{UserLiveChannelDto, UserLiveGroupDto};
use std::rc::Rc;
use yew::{platform::spawn_local, prelude::*};

const GUIDE_KEY: &str = "tp-web-live-guide";
const GUIDE_BEFORE_SECS: i64 = 2 * 3600;
const GUIDE_AFTER_SECS: i64 = 24 * 3600;

fn guide_window(shown: bool) -> Option<GuideWindow> {
    let now = chrono::Utc::now().timestamp();
    shown.then_some((now - GUIDE_BEFORE_SECS, now + GUIDE_AFTER_SECS))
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
    open: Option<Rc<str>>,
    on_open: Callback<Rc<str>>,
}

#[component]
fn GroupMenu(props: &GroupMenuProps) -> Html {
    let onclick = props.on_open.reform(|(name, _): (String, MouseEvent)| Rc::from(name));
    props
        .groups
        .iter()
        .map(|group| {
            let active = props.open.as_deref() == Some(group.name.as_str());
            html! {
                <MenuItem
                    key={group.name.clone()}
                    name={group.name.clone()}
                    label={group.name.clone()}
                    class={if active { "active" } else { "" }}
                    trailing={html! { <span class="tp__web-live__count">{ group.channel_count }</span> }}
                    onclick={onclick.clone()}
                />
            }
        })
        .collect()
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
    html! {
        <MenuItem
            name={channel.virtual_id.to_string()}
            label={channel.name.clone()}
            class={classes!("tp__web-live__channel", props.active.then_some("active")).to_string()}
            leading={html! { <><span class="tp__web-live__number">{ channel.channel_no }</span>{ logo }</> }}
            {onclick}
        />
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
    let service = use_memo((), |()| WebLiveService::new());
    let groups = use_state(|| Groups::Loading);
    let attempt = use_state(|| 0_u32);
    let list = use_reducer(ChannelList::default);
    let playing = use_state(|| None::<Rc<UserLiveChannelDto>>);
    let guide_shown = use_state(|| get_local_storage_item(GUIDE_KEY).is_some_and(|value| value == "1"));
    let resize_tick = use_state(|| 0_u64);

    {
        let (service, groups, list) = (Rc::clone(&service), groups.setter(), list.dispatcher());
        let guide_shown = *guide_shown;
        use_effect_with(*attempt, move |_| {
            groups.set(Groups::Loading);
            spawn_local(async move {
                groups.set(match service.groups().await {
                    Ok(loaded) => {
                        let loaded = loaded.unwrap_or_default();
                        if let Some(first) = loaded.first() {
                            list.dispatch(ChannelAction::Open(
                                Rc::from(first.name.as_str()),
                                guide_window(guide_shown),
                            ));
                        }
                        Groups::Loaded(Rc::new(loaded))
                    }
                    Err(_) => Groups::Failed,
                });
            });
        });
    }
    {
        let (service, dispatcher) = (Rc::clone(&service), list.dispatcher());
        use_effect_with(list.request(), move |request| {
            if let Some(request) = request.clone() {
                spawn_local(async move {
                    let page = match request.window {
                        Some(window) => {
                            let page = service.guide(&request.group, request.offset, window).await;
                            page.map(|page| page.map(Page::Guide))
                        }
                        None => {
                            service.channels(&request.group, request.offset).await.map(|page| page.map(Page::Channels))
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
        let (list, guide_shown) = (list.dispatcher(), *guide_shown);
        Callback::from(move |group| list.dispatch(ChannelAction::Open(group, guide_window(guide_shown))))
    };
    let on_guide = {
        let (list, guide_shown) = (list.clone(), guide_shown.clone());
        Callback::from(move |_: String| {
            let shown = !*guide_shown;
            set_local_storage_item(GUIDE_KEY, if shown { "1" } else { "0" });
            guide_shown.set(shown);
            if let Some(group) = list.group.clone() {
                list.dispatch(ChannelAction::Open(group, guide_window(shown)));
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

    let picture = match &*playing {
        Some(channel) => html! {
            <>
                <WebPlayerStage virtual_id={channel.virtual_id} />
                <div class="tp__web-live__title">
                    <h2>{ &channel.name }</h2>
                    <span>{ &channel.group }</span>
                </div>
            </>
        },
        None => html! { <NoContent icon="Live" text={translate.t("MESSAGES.WEB_PLAYER.CHOOSE_CHANNEL")} /> },
    };
    let playing_id = playing.as_ref().map(|channel| channel.virtual_id);
    let group_key = list.group.as_deref().unwrap_or_default().to_string();
    let channels = html! {
        <>
            <div class="tp__web-live__tools">
                <TextButton
                    name="guide"
                    icon="Epg"
                    title={translate.t("LABEL.PLAYLIST_EPG")}
                    aria_pressed={Some(guide_shown.to_string())}
                    class={if *guide_shown { "primary" } else { "" }}
                    onclick={on_guide}
                />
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
    let (initial_size, max_size, storage_key) = if *guide_shown {
        ("48rem", "120rem", "tp-web-live-guide-width")
    } else {
        ("20rem", "36rem", "tp-web-live-channels-width")
    };
    let watching = html! {
        <SplitPane
            class="tp__web-live__watching"
            first_class={classes!("tp__web-live__menu", guide_shown.then_some("tp__web-live__menu--guide"))}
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
            first={html! { <GroupMenu groups={loaded} open={list.group.clone()} {on_open} /> }}
            second={watching}
            initial_size="14rem"
            min_size="8rem"
            max_size="24rem"
            stack_on_mobile={true}
            storage_key="tp-web-live-groups-width"
        />
    }
}
