use super::{
    channels::{ChannelAction, ChannelList},
    WebPlayerStage,
};
use crate::{
    app::components::{
        menu_item::MenuItem, music::library::InfiniteScrollTrigger, LoadingIndicator, NoContent, SplitPane,
    },
    i18n::use_translation,
    services::WebLiveService,
};
use shared::model::{UserLiveChannelDto, UserLiveGroupDto};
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
    let service = use_memo((), |()| WebLiveService::new());
    let groups = use_state(|| Groups::Loading);
    let attempt = use_state(|| 0_u32);
    let list = use_reducer(ChannelList::default);
    let playing = use_state(|| None::<Rc<UserLiveChannelDto>>);

    {
        let (service, groups, list) = (Rc::clone(&service), groups.setter(), list.dispatcher());
        use_effect_with(*attempt, move |_| {
            groups.set(Groups::Loading);
            spawn_local(async move {
                groups.set(match service.groups().await {
                    Ok(loaded) => {
                        let loaded = loaded.unwrap_or_default();
                        if let Some(first) = loaded.first() {
                            list.dispatch(ChannelAction::Open(Rc::from(first.name.as_str())));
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
                    dispatcher.dispatch(match service.channels(&request.group, request.offset).await {
                        Ok(Some(page)) => ChannelAction::Loaded(request.serial, page),
                        Ok(None) | Err(_) => ChannelAction::Failed(request.serial),
                    });
                });
            }
        });
    }

    let on_open = {
        let list = list.dispatcher();
        Callback::from(move |group| list.dispatch(ChannelAction::Open(group)))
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
    let watching = html! {
        <SplitPane
            class="tp__web-live__watching"
            first_class="tp__web-live__menu"
            second_class="tp__web-live__picture"
            // A new list starts at its top.
            first={html! {
                <ChannelMenu
                    key={list.group.as_deref().unwrap_or_default().to_string()}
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
