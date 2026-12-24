use super::{
    channels::{
        favourites_page_to_live_page, initial_live_group, show_favourites_group, ChannelAction, ChannelList, LiveGroup,
    },
    favourites::{use_live_favourites_count, FavouriteButton, WebFavouritesContext},
    WebPlayerStage,
};
use crate::{
    app::components::{
        menu_item::MenuItem, music::library::InfiniteScrollTrigger, LoadingIndicator, NoContent, SplitPane,
    },
    i18n::use_translation,
    services::{WebFavouritesService, WebLiveService},
};
use shared::model::{PlayerFavouriteKind, UserLiveChannelDto, UserLiveGroupDto};
use std::rc::Rc;
use yew::{platform::spawn_local, prelude::*};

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
        <MenuItem
            name={channel.virtual_id.to_string()}
            label={channel.name.clone()}
            class={classes!("tp__web-live__channel", props.active.then_some("active")).to_string()}
            leading={html! { <><span class="tp__web-live__number">{ number }</span>{ logo }</> }}
            {onclick}
        />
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
    let translate = use_translation();
    let list = &props.list;
    let on_reached = {
        let list = list.dispatcher();
        Callback::from(move |()| list.dispatch(ChannelAction::More))
    };
    let onaction = {
        let list = list.dispatcher();
        Callback::from(move |()| list.dispatch(ChannelAction::Retry))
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
            if list.failed {
                <NoContent
                    icon="Warn"
                    text={translate.t("MESSAGES.WEB_PLAYER.SERVER")}
                    action_label={translate.t("LABEL.RETRY")}
                    action_icon="Refresh"
                    {onaction}
                />
            }
            <LoadingIndicator loading={list.is_loading()} />
        </>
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

    {
        let (service, groups, list, fav_ctx) =
            (Rc::clone(&service), groups.setter(), list.dispatcher(), fav_ctx.clone());
        use_effect_with(*attempt, move |_| {
            groups.set(Groups::Loading);
            spawn_local(async move {
                groups.set(match service.groups().await {
                    Ok(loaded) => {
                        let loaded = loaded.unwrap_or_default();
                        let fav_count = fav_ctx.as_ref().map_or(0, WebFavouritesContext::live_count);
                        if let Some(first) = initial_live_group(fav_count, &loaded) {
                            list.dispatch(ChannelAction::Open(first));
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
                    let action = match &request.group {
                        LiveGroup::Favourites => {
                            match fav_service.list(Some(PlayerFavouriteKind::Live), request.offset).await {
                                Ok(Some(page)) => {
                                    ChannelAction::Loaded(request.serial, favourites_page_to_live_page(page))
                                }
                                Ok(None) | Err(_) => ChannelAction::Failed(request.serial),
                            }
                        }
                        LiveGroup::Named(name) => match service.channels(name, request.offset).await {
                            Ok(Some(page)) => ChannelAction::Loaded(request.serial, page),
                            Ok(None) | Err(_) => ChannelAction::Failed(request.serial),
                        },
                    };
                    dispatcher.dispatch(action);
                });
            }
        });
    }

    let on_open = {
        let list = list.dispatcher();
        use_callback((), move |group, ()| list.dispatch(ChannelAction::Open(group)))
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
                    <FavouriteButton kind={PlayerFavouriteKind::Live} virtual_id={channel.virtual_id} />
                </div>
            </>
        },
        None => html! { <NoContent icon="Live" text={translate.t("MESSAGES.WEB_PLAYER.CHOOSE_CHANNEL")} /> },
    };
    let watching = html! {
        <SplitPane
            class="tp__web-live__watching"
            first_class="tp__web-live__menu"
            second_class="tp__web-live__picture"
            // A new list starts at its top.
            first={html! {
                <ChannelMenu
                    key={list.group.as_ref().map(LiveGroup::key).unwrap_or_default()}
                    list={list.clone()}
                    playing={playing.as_ref().map(|channel| channel.virtual_id)}
                    {on_select}
                />
            }}
            second={picture}
            initial_size="20rem"
            min_size="12rem"
            max_size="36rem"
            stack_on_mobile={true}
            storage_key="tp-web-live-channels-width"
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
